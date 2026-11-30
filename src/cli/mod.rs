/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   命令行定义(clap)与子命令分发
 *
 * @author  Claude Code
 * @date    2026/11/30
 *
 * @version
 *  date        |version |author              |message
 *  :----       |:----   |:----               |:------
 *  2026/11/30  |V1.0.0  |Claude Code         |create
 *  2026/11/30  |V1.1.0  |Claude Code         |新增 attach 子命令
 *  2026/11/30  |V1.2.0  |Claude Code         |新增 mcp 子命令
 * @warning
 */

pub mod attach;
pub mod commands;

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::log::export::ExportFormat;

/* 命令行入口 */
#[derive(Parser, Debug)]
#[command(name = "sharecore", version, about = "AI 与人共享终端、串口会话的本地 core")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

/* 子命令 */
#[derive(Subcommand, Debug)]
pub enum Command {
    /* 前台运行 core；通常由其他子命令自动拉起，不需要手动执行 */
    #[command(about = "运行 core 服务(通常由其他命令自动拉起)")]
    Server,
    /* 创建会话 */
    #[command(about = "创建会话")]
    New {
        #[command(subcommand)]
        kind: NewKind,
    },
    /* 列出会话 */
    #[command(about = "列出会话")]
    Ls {
        #[arg(long, help = "以 JSON 输出")]
        json: bool,
    },
    /* 关闭会话 */
    #[command(about = "关闭会话")]
    Kill {
        #[arg(help = "会话 id 或名字")]
        session: String,
    },
    /* 把当前终端接到会话上，类似 tmux attach */
    #[command(about = "接入会话：实时查看并输入，Ctrl+] 再按 d 脱离")]
    Attach {
        #[arg(help = "会话 id 或名字")]
        session: String,
        #[arg(short = 'r', long, help = "只读：只看不写")]
        readonly: bool,
        #[arg(long, help = "客户端名，缺省为本机用户名")]
        name: Option<String>,
    },
    /* 导出日志；参数是已存在的文件时直接读文件，不需要 core */
    #[command(about = "导出会话日志")]
    Export {
        #[arg(help = "会话 id、会话名，或日志文件路径")]
        target: String,
        #[arg(long, value_enum, default_value = "text", help = "导出格式")]
        format: FormatArg,
        #[arg(short = 'o', long, help = "输出文件，缺省输出到标准输出")]
        output: Option<PathBuf>,
    },
    /* 列出日志文件 */
    #[command(about = "列出日志文件，最新的在前")]
    Logs,
    /* 列出串口 */
    #[command(about = "列出本机串口")]
    Ports,
    /* 由 Claude Code 等 MCP 客户端拉起，stdin/stdout 上走 JSON-RPC，不要在终端里手动运行 */
    #[command(about = "运行 MCP 服务(stdio)，把会话操作暴露给 AI")]
    Mcp {
        #[arg(long, default_value = "claude", help = "AI 的客户端名，日志里记为 ai:<name>")]
        name: String,
    },
}

/* new 的会话类型 */
#[derive(Subcommand, Debug)]
pub enum NewKind {
    /* 终端会话 */
    #[command(about = "创建终端会话")]
    Terminal {
        #[arg(long, help = "会话名")]
        name: Option<String>,
        #[arg(long, help = "要启动的程序，缺省为系统默认 shell")]
        program: Option<String>,
        #[arg(long, help = "工作目录")]
        cwd: Option<String>,
        #[arg(long, help = "初始列数")]
        cols: Option<u16>,
        #[arg(long, help = "初始行数")]
        rows: Option<u16>,
        #[arg(last = true, help = "传给程序的参数，写在 -- 之后")]
        args: Vec<String>,
    },
    /* 串口会话 */
    #[command(about = "创建串口会话")]
    Serial {
        #[arg(long, help = "端口名，如 COM3 或 /dev/ttyUSB0")]
        port: String,
        #[arg(long, help = "波特率，缺省 115200")]
        baud: Option<u32>,
        #[arg(long, value_parser = clap::value_parser!(u8).range(5..=8), help = "数据位 5 到 8")]
        data_bits: Option<u8>,
        #[arg(long, value_enum, help = "校验位")]
        parity: Option<ParityArg>,
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=2), help = "停止位 1 或 2")]
        stop_bits: Option<u8>,
        #[arg(long, value_enum, help = "流控")]
        flow: Option<FlowArg>,
        #[arg(long, help = "断线后不自动重连")]
        no_reconnect: bool,
        #[arg(long, help = "会话名")]
        name: Option<String>,
    },
}

/* 导出格式的命令行取值；ExportFormat 属于日志模块，不引入 clap 依赖 */
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatArg {
    Text,
    Raw,
}

impl From<FormatArg> for ExportFormat {
    fn from(arg: FormatArg) -> Self {
        match arg {
            FormatArg::Text => ExportFormat::Text,
            FormatArg::Raw => ExportFormat::Raw,
        }
    }
}

/* 校验位的命令行取值，字面量与协议里的 parity 一致 */
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParityArg {
    None,
    Odd,
    Even,
}

impl ParityArg {
    /**
     * @brief  协议里的 parity 字面量
     * @return "none"、"odd" 或 "even"
     */
    pub fn as_str(self) -> &'static str {
        match self {
            ParityArg::None => "none",
            ParityArg::Odd => "odd",
            ParityArg::Even => "even",
        }
    }
}

/* 流控的命令行取值，字面量与协议里的 flow 一致 */
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowArg {
    None,
    Software,
    Hardware,
}

impl FlowArg {
    /**
     * @brief  协议里的 flow 字面量
     * @return "none"、"software" 或 "hardware"
     */
    pub fn as_str(self) -> &'static str {
        match self {
            FlowArg::None => "none",
            FlowArg::Software => "software",
            FlowArg::Hardware => "hardware",
        }
    }
}

/**
 * @brief  执行子命令
 * @param[in] cli  解析后的命令行
 * @return 成功为 Ok；失败的错误信息由调用方以 `error: ` 前缀输出
 */
pub async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Command::Server => commands::server().await,
        Command::New { kind } => commands::new_session(kind).await,
        Command::Ls { json } => commands::ls(json).await,
        Command::Kill { session } => commands::kill(&session).await,
        Command::Attach {
            session,
            readonly,
            name,
        } => attach::attach_cmd(session, readonly, name).await,
        Command::Export { target, format, output } => commands::export(&target, format.into(), output.as_deref()).await,
        Command::Logs => commands::logs(),
        Command::Ports => commands::ports(),
        Command::Mcp { name } => crate::mcp::run(name).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_terminal_with_trailing_args() {
        let cli = Cli::try_parse_from([
            "sharecore",
            "new",
            "terminal",
            "--name",
            "n",
            "--cols",
            "100",
            "--",
            "-c",
            "echo hi",
        ])
        .unwrap();
        match cli.command {
            Command::New {
                kind: NewKind::Terminal {
                    name, cols, rows, args, ..
                },
            } => {
                assert_eq!(name.as_deref(), Some("n"));
                assert_eq!(cols, Some(100));
                assert_eq!(rows, None);
                assert_eq!(args, ["-c", "echo hi"]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_attach_options() {
        let cli = Cli::try_parse_from(["sharecore", "attach", "m1", "-r", "--name", "bob"]).unwrap();
        match cli.command {
            Command::Attach {
                session,
                readonly,
                name,
            } => {
                assert_eq!(session, "m1");
                assert!(readonly);
                assert_eq!(name.as_deref(), Some("bob"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let cli = Cli::try_parse_from(["sharecore", "attach", "3"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Attach {
                readonly: false,
                name: None,
                ..
            }
        ));
        assert!(Cli::try_parse_from(["sharecore", "attach"]).is_err());
    }

    #[test]
    fn parses_mcp_name_with_default() {
        let cli = Cli::try_parse_from(["sharecore", "mcp"]).unwrap();
        assert!(matches!(cli.command, Command::Mcp { ref name } if name == "claude"));
        let cli = Cli::try_parse_from(["sharecore", "mcp", "--name", "bot"]).unwrap();
        assert!(matches!(cli.command, Command::Mcp { ref name } if name == "bot"));
    }

    #[test]
    fn rejects_out_of_range_serial_values() {
        assert!(Cli::try_parse_from(["sharecore", "new", "serial", "--port", "COM1", "--stop-bits", "3"]).is_err());
        assert!(Cli::try_parse_from(["sharecore", "new", "serial", "--port", "COM1", "--data-bits", "9"]).is_err());
        assert!(Cli::try_parse_from(["sharecore", "new", "serial", "--port", "COM1", "--parity", "mark"]).is_err());
        assert!(Cli::try_parse_from(["sharecore", "new", "serial"]).is_err());
    }
}
