use serde::{Deserialize, Serialize};
use serde_json::Value;

/// mpv 互換 JSON IPC のコマンド要求。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandRequest {
    pub command: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<u64>,
}

/// mpv 互換 JSON IPC のコマンド応答。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<u64>,
}

impl CommandResponse {
    pub fn success(data: Option<Value>, request_id: Option<u64>) -> Self {
        Self {
            data,
            error: "success".to_string(),
            request_id,
        }
    }

    pub fn invalid_parameter(request_id: Option<u64>) -> Self {
        Self {
            data: None,
            error: "invalid parameter".to_string(),
            request_id,
        }
    }

    pub fn property_unavailable(request_id: Option<u64>) -> Self {
        Self {
            data: None,
            error: "property unavailable".to_string(),
            request_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_uses_mpv_error_words() {
        assert_eq!(
            serde_json::to_string(&CommandResponse::success(None, Some(7))).unwrap(),
            r#"{"error":"success","request_id":7}"#
        );
        assert_eq!(
            CommandResponse::invalid_parameter(None).error,
            "invalid parameter"
        );
        assert_eq!(
            CommandResponse::property_unavailable(None).error,
            "property unavailable"
        );
    }
}
