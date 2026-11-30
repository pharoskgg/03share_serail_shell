/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   sharecore 库入口，导出各模块
 *
 * @author  Claude Code
 * @date    2026/11/25
 *
 * @version
 *  date        |version |author              |message
 *  :----       |:----   |:----               |:------
 *  2026/11/25  |V1.0.0  |Claude Code         |create
 *  2026/11/30  |V1.1.0  |Claude Code         |导出 mcp 模块
 * @warning
 */

pub mod backend;
pub mod cli;
pub mod client;
pub mod log;
pub mod mcp;
pub mod paths;
pub mod permission;
pub mod protocol;
pub mod server;
pub mod session;
pub mod text;
