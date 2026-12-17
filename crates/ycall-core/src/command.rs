//! Commands the UI sends to the connection. The JSON produced here is the same
//! shape the UI used to build with `json!`; the connection adds `request` and,
//! for text, strips `channel` after the local channel check.
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Join {
        channel: String,
        password: String,
    },
    Text {
        channel: String,
        text: String,
    },
    Voice {
        request: String,
    },
    Controls {
        request: String,
        send: bool,
        receive: bool,
    },
}

impl Command {
    pub(crate) fn to_json(&self) -> Value {
        match self {
            Self::Join { channel, password } => {
                json!({"type":"join","channel":channel,"password":password})
            }
            Self::Text { channel, text } => {
                json!({"type":"text","scope":"channel","channel":channel,"text":text})
            }
            Self::Voice { request } => {
                json!({"type":"voice","request":request})
            }
            Self::Controls {
                request,
                send,
                receive,
            } => {
                json!({"type":"controls","request":request,"send":send,"receive":receive})
            }
        }
    }
}
