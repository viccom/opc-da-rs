//! IPC payload types and the subscription runner that drives
//! `Channel<SubscriptionEventDto>` from a live `SubscriptionHandle::rx`.

pub mod fusion_runner;
pub mod subscription_runner;

use serde::{Deserialize, Serialize};

use opc_da_client::TagValue;

/// One update pushed to the WebView's subscription channel.
///
/// Field names mirror `opc_da_client::TagValue` (0.3.0):
/// `tag_id` / `value` / `quality` / `timestamp`. All are display strings;
/// the frontend renders them verbatim.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagUpdate {
    /// Tag identifier (fully-qualified path).
    pub tag_id: String,
    /// Display value (string form of the underlying OPC value).
    pub value: String,
    /// OPC data type display name (e.g. `"Float"`, `"Boolean"`, `"Array of String"`).
    pub data_type: String,
    /// Server timestamp (local-time string).
    pub timestamp: String,
    /// Quality string (e.g. `"Good"` / `"Bad"` / `"Uncertain"`).
    pub quality: String,
}

impl From<TagValue> for TagUpdate {
    fn from(t: TagValue) -> Self {
        Self {
            tag_id: t.tag_id,
            value: t.value,
            data_type: t.data_type,
            timestamp: t.timestamp,
            quality: t.quality,
        }
    }
}

/// `FusionReader` 推给前端的事件（订阅优先 + 订阅不通自动同步兜底）。
///
/// `#[serde(tag = "kind")]` 让前端按 `ev.kind` 判别：`"Batch"` / `"Subscribed"` /
/// `"Fallback"`。批量标签值复用 [`TagUpdate`]，前端订阅表格渲染逻辑一致。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum FusionEventDto {
    /// 一批标签值（订阅推送或同步兜底读产生）。
    Batch {
        /// 本批标签值。
        values: Vec<TagUpdate>,
    },
    /// 订阅建立成功，进入推送模式。
    Subscribed,
    /// 切到同步兜底，携带原因（前端在 group 状态显示）。
    Fallback {
        /// 兜底原因（订阅失败 / 回调静默 / 推送流关闭等）。
        message: String,
    },
}

/// 普通订阅推给前端的事件（按批发送）。
///
/// 后端 runner 每 ~16 ms（或满批）把一批 [`TagUpdate`] 合并成一条 IPC 消息：
/// 10 000 tag @1 Hz 从 10 000 次/秒降到约 60 次/秒，避免 WebView2 在逐条消息
/// 分发上消耗大量 CPU。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum SubscriptionEventDto {
    /// 一批标签更新（保持到达顺序）。
    Batch {
        /// 本批标签值。
        values: Vec<TagUpdate>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update() -> TagUpdate {
        TagUpdate {
            tag_id: "Random.Int4.0".to_string(),
            value: "42".to_string(),
            data_type: "Integer".to_string(),
            timestamp: "2026-01-01 00:00:00".to_string(),
            quality: "Good".to_string(),
        }
    }

    #[test]
    fn batch_events_serialize_with_kind_and_values() {
        let sub = serde_json::to_value(SubscriptionEventDto::Batch {
            values: vec![update()],
        })
        .expect("serialize subscription batch");
        assert_eq!(sub["kind"], "Batch");
        assert_eq!(sub["values"][0]["tag_id"], "Random.Int4.0");

        let fusion = serde_json::to_value(FusionEventDto::Batch {
            values: vec![update()],
        })
        .expect("serialize fusion batch");
        assert_eq!(fusion["kind"], "Batch");
        assert_eq!(fusion["values"][0]["value"], "42");
    }
}
