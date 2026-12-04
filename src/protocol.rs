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

    pub fn operation_error(request_id: Option<u64>) -> Self {
        Self {
            data: None,
            error: "error".to_string(),
            request_id,
        }
    }
}

/// observe_property に対応する mpv 互換イベントを作る。
pub fn property_change_event(id: u64, name: &str, data: Value) -> Value {
    serde_json::json!({
        "event": "property-change",
        "id": id,
        "name": name,
        "data": data,
    })
}

/// 名前だけの mpv 互換イベントを作る。
pub fn simple_event(name: &str) -> Value {
    serde_json::json!({ "event": name })
}

/// end-file イベントを作る。
pub fn end_file_event(reason: &str) -> Value {
    serde_json::json!({
        "event": "end-file",
        "reason": reason,
    })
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
