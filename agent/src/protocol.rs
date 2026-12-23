use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMessage {
    Hello {
        agent_version: String,
        hostname: String,
        os: String,
    },
    Heartbeat {
        ts: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PanelMessage {
    Welcome {
        machine_id: String,
        #[serde(default)]
        heartbeat_interval_ms: Option<u64>,
    },
    HelloAck,
    HeartbeatAck {
        ts: u64,
    },
    Error {
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_messages_serialise_with_type_tag() {
        let hello = AgentMessage::Hello {
            agent_version: "0.1.0".into(),
            hostname: "kabir-box".into(),
            os: "linux".into(),
        };
        assert_eq!(
            serde_json::to_string(&hello).unwrap(),
            r#"{"type":"hello","agent_version":"0.1.0","hostname":"kabir-box","os":"linux"}"#
        );
        let heartbeat = AgentMessage::Heartbeat { ts: 12345 };
        assert_eq!(
            serde_json::to_string(&heartbeat).unwrap(),
            r#"{"type":"heartbeat","ts":12345}"#
        );
    }

    #[test]
    fn panel_messages_deserialise() {
        let welcome: PanelMessage =
            serde_json::from_str(r#"{"type":"welcome","machine_id":"m_1","heartbeat_interval_ms":250}"#)
                .unwrap();
        assert_eq!(
            welcome,
            PanelMessage::Welcome {
                machine_id: "m_1".into(),
                heartbeat_interval_ms: Some(250)
            }
        );

        let ack: PanelMessage =
            serde_json::from_str(r#"{"type":"heartbeat_ack","ts":99}"#).unwrap();
        assert_eq!(ack, PanelMessage::HeartbeatAck { ts: 99 });

        let hello_ack: PanelMessage = serde_json::from_str(r#"{"type":"hello_ack"}"#).unwrap();
        assert_eq!(hello_ack, PanelMessage::HelloAck);

        let err: PanelMessage =
            serde_json::from_str(r#"{"type":"error","message":"invalid_json"}"#).unwrap();
        assert_eq!(err, PanelMessage::Error { message: "invalid_json".into() });
    }
}
