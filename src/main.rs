/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   sharecore 可执行入口，解析命令行并分发到各子命令
 *
 * @author  Claude Code
 * @date    2026/11/25
 *
 * @version
 *  date        |version |author              |message
 *  :----       |:----   |:----               |:------
 *  2026/11/25  |V1.0.0  |Claude Code         |create
 *  2026/11/30  |V1.1.0  |Claude Code         |CLI 子命令
 * @warning
 */

use clap::Parser;

use sharecore::cli::{self, Cli};

fn main() {
    let cli = Cli::parse();
    /* 所有子命令共用多线程运行时：server 需要它，其余命令的开销可以忽略 */
    let code = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => match runtime.block_on(cli::run(cli)) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error: {e:#}");
                1
            }
        },
        Err(e) => {
            eprintln!("error: create runtime: {e}");
            1
        }
    };
    std::process::exit(code);
}
