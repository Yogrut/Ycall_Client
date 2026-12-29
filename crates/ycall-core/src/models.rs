//! Server control-channel payloads. Only fields the client interprets are
//! modelled; the Server may send more and serde ignores the rest.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    pub access: Access,
    #[serde(default)]
    pub server: Option<ServerInfo>,
    pub channels: Vec<Channel>,
    pub members: Vec<Member>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Access {
    pub admin: bool,
    #[serde(default)]
    pub server: Vec<String>,
    #[serde(default)]
    pub channels: Vec<ChannelAccess>,
}

impl Access {
    /// Server-scoped capability check matching the server's effective access
    /// model (administrators always pass).
    pub fn can_server(&self, capability: &str) -> bool {
        self.admin || self.server.iter().any(|granted| granted == capability)
    }

    /// Channel-scoped check matching `AccessState::can`: the channel must be
    /// visible (`view_channel`) and grant the requested capability.
    pub fn can_channel(&self, channel: &str, capability: &str) -> bool {
        self.admin
            || self.channels.iter().any(|access| {
                access.channel == channel
                    && access
                        .capabilities
                        .iter()
                        .any(|granted| granted == "view_channel")
                    && access
                        .capabilities
                        .iter()
                        .any(|granted| granted == capability)
            })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ChannelAccess {
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerInfo {
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub welcome: String,
    #[serde(default)]
    pub max_members: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Channel {
    pub id: String,
    pub name: String,
    pub kind: ChannelKind,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    Text,
    Voice,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Member {
    pub uid: String,
    pub nickname: String,
    pub channel: String,
    #[serde(default)]
    pub slot: u16,
    #[serde(default)]
    pub admin: bool,
    #[serde(default)]
    pub priority: bool,
    #[serde(default)]
    pub input_muted: bool,
    #[serde(default)]
    pub output_muted: bool,
    #[serde(default)]
    pub permissions: Permissions,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Permissions {
    #[serde(default = "default_speak")]
    pub speak: bool,
    #[serde(default)]
    pub text: bool,
    #[serde(default)]
    pub attach_files: bool,
    #[serde(default)]
    pub upload: bool,
    #[serde(default)]
    pub download: bool,
    #[serde(default)]
    pub delete_files: bool,
}

fn default_speak() -> bool {
    true
}

impl Default for Permissions {
    fn default() -> Self {
        Self {
            speak: true,
            text: false,
            attach_files: false,
            upload: false,
            download: false,
            delete_files: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TextMessage {
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub channel: String,
    pub text: String,
    #[serde(default)]
    pub seq: Option<i64>,
    #[serde(default)]
    pub created_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceEndpoint {
    pub request: String,
    pub voice: String,
    pub protocol: u8,
    pub address: String,
    pub server_key: String,
    pub max_datagram: u16,
    pub max_opus: u16,
}
