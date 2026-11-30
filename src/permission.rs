/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   权限检查点：客户端身份、操作类型、只读判定与 core 统一错误类型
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

use serde::{Deserialize, Serialize};

use crate::backend::BackendError;

/* 客户端角色；日志来源前缀由它决定，用于事后区分 AI 与人的输入 */
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Ai,
    Human,
}

/* 一个已握手的连接的身份 */
#[derive(Debug, Clone)]
pub struct ClientInfo {
    pub conn_id: u64,
    pub name: String,
    pub role: Role,
    pub readonly: bool,
}

impl ClientInfo {
    /**
     * @brief  日志中记录的输入来源
     * @return "ai:<name>" 或 "human:<name>"
     */
    pub fn source(&self) -> String {
        match self.role {
            Role::Ai => format!("ai:{}", self.name),
            Role::Human => format!("human:{}", self.name),
        }
    }
}

/* 需要经过权限检查的操作 */
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Create,
    Close,
    Write,
    Resize,
    SetInput,
    Read,
    Export,
}

/* 错误信息会原样出现在协议错误消息里，所以用英文；code() 是协议里稳定的机器可读错误码 */
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum CoreError {
    #[error("session not found")]
    NotFound,
    #[error("client is readonly")]
    Readonly,
    #[error("session input is disabled")]
    InputDisabled,
    #[error("invalid params: {0}")]
    InvalidParams(String),
    #[error("busy: {0}")]
    Busy(String),
    #[error("unsupported operation")]
    Unsupported,
    #[error("io error: {0}")]
    Io(String),
    #[error("bad request: {0}")]
    BadRequest(String),
}

impl CoreError {
    /**
     * @brief  协议错误码
     * @return 蛇形命名的错误码，例如 "readonly"
     */
    pub fn code(&self) -> &'static str {
        match self {
            CoreError::NotFound => "not_found",
            CoreError::Readonly => "readonly",
            CoreError::InputDisabled => "input_disabled",
            CoreError::InvalidParams(_) => "invalid_params",
            CoreError::Busy(_) => "busy",
            CoreError::Unsupported => "unsupported",
            CoreError::Io(_) => "io",
            CoreError::BadRequest(_) => "bad_request",
        }
    }
}

impl From<BackendError> for CoreError {
    fn from(err: BackendError) -> Self {
        match err {
            BackendError::Unsupported => CoreError::Unsupported,
            BackendError::InvalidParams(msg) => CoreError::InvalidParams(msg),
            BackendError::Busy(msg) => CoreError::Busy(msg),
            BackendError::Io(msg) => CoreError::Io(msg),
        }
    }
}

/**
 * @brief  检查客户端能否执行某个操作
 * @param[in] c   客户端身份
 * @param[in] op  要执行的操作
 * @return 只读客户端执行会改变会话的操作时为 Readonly，其余为 Ok
 */
pub fn check_permission(c: &ClientInfo, op: Op) -> Result<(), CoreError> {
    let mutating = matches!(op, Op::Create | Op::Close | Op::Write | Op::Resize | Op::SetInput);
    if c.readonly && mutating {
        return Err(CoreError::Readonly);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(role: Role, readonly: bool) -> ClientInfo {
        ClientInfo {
            conn_id: 1,
            name: "n".to_string(),
            role,
            readonly,
        }
    }

    #[test]
    fn readonly_rejected_for_mutating_ops() {
        let ro = client(Role::Human, true);
        for op in [Op::Create, Op::Close, Op::Write, Op::Resize, Op::SetInput] {
            assert_eq!(check_permission(&ro, op), Err(CoreError::Readonly), "{op:?}");
        }
        for op in [Op::Read, Op::Export] {
            assert_eq!(check_permission(&ro, op), Ok(()), "{op:?}");
        }
    }

    #[test]
    fn writable_client_allowed_everything() {
        let rw = client(Role::Ai, false);
        for op in [
            Op::Create,
            Op::Close,
            Op::Write,
            Op::Resize,
            Op::SetInput,
            Op::Read,
            Op::Export,
        ] {
            assert_eq!(check_permission(&rw, op), Ok(()), "{op:?}");
        }
    }

    #[test]
    fn source_has_role_prefix() {
        assert_eq!(client(Role::Ai, false).source(), "ai:n");
        assert_eq!(client(Role::Human, false).source(), "human:n");
    }

    #[test]
    fn role_serializes_lowercase() {
        assert_eq!(serde_json::to_string(&Role::Ai).unwrap(), "\"ai\"");
        let back: Role = serde_json::from_str("\"human\"").unwrap();
        assert_eq!(back, Role::Human);
    }

    #[test]
    fn error_codes_cover_every_variant() {
        let cases = [
            (CoreError::NotFound, "not_found"),
            (CoreError::Readonly, "readonly"),
            (CoreError::InputDisabled, "input_disabled"),
            (CoreError::InvalidParams("x".into()), "invalid_params"),
            (CoreError::Busy("x".into()), "busy"),
            (CoreError::Unsupported, "unsupported"),
            (CoreError::Io("x".into()), "io"),
            (CoreError::BadRequest("x".into()), "bad_request"),
        ];
        for (err, code) in cases {
            assert_eq!(err.code(), code, "{err:?}");
        }
    }

    #[test]
    fn backend_errors_map_one_to_one() {
        assert_eq!(CoreError::from(BackendError::Unsupported), CoreError::Unsupported);
        assert_eq!(
            CoreError::from(BackendError::InvalidParams("p".into())),
            CoreError::InvalidParams("p".into())
        );
        assert_eq!(
            CoreError::from(BackendError::Busy("b".into())),
            CoreError::Busy("b".into())
        );
        assert_eq!(CoreError::from(BackendError::Io("i".into())), CoreError::Io("i".into()));
    }
}
