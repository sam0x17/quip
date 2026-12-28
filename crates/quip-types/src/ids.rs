use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};
use uuid::Uuid;

macro_rules! id_type {
    ($($name:ident),+ $(,)?) => {$(
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub Uuid);

        impl $name {
            pub fn new() -> Self { Self(Uuid::now_v7()) }
        }

        impl Default for $name {
            fn default() -> Self { Self::new() }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { self.0.fmt(f) }
        }

        impl FromStr for $name {
            type Err = uuid::Error;
            fn from_str(value: &str) -> Result<Self, Self::Err> { value.parse().map(Self) }
        }
    )+};
}

impl JobId {
    /// The last eight hex digits shown in a chat's background job list.
    /// Use the full ID for lookups.
    pub fn short(self) -> String {
        format!("{:08x}", self.0.as_u128() as u32)
    }
}

impl SessionId {
    /// A version 8 ID for a client-defined, stable 128-bit digest prefix.
    pub fn from_digest(mut bytes: [u8; 16]) -> Self {
        bytes[6] = (bytes[6] & 0x0f) | 0x80;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Self(Uuid::from_bytes(bytes))
    }
}

id_type!(
    SessionId,
    BranchId,
    NodeId,
    CommandId,
    RunId,
    ToolInvocationId,
    MailId,
    EnvironmentId,
    GoalId,
    JobId,
    ModelJobId
);
