//! Wire types shared by the server and the CLI. Field names and omission
//! rules match the Go version's JSON so the web UI and scripts keep working.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::timefmt::serde_time;

fn is_zero(v: &i64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// A URL found in a capture; `text` is the anchor text, if any.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Link {
    pub url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
}

/// The message a webhook appears to carry.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Sms {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub to: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub from: String,
    pub text: String,
}

/// A non-body MIME part; fetch it at /mail/{id}/part/{index}.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Attachment {
    pub index: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub filename: String,
    pub content_type: String,
    pub size: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub content_id: String,
    #[serde(skip_serializing_if = "is_false")]
    pub inline: bool,
}

/// A captured SMTP message after MIME parsing.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Mail {
    pub id: String,
    #[serde(with = "serde_time")]
    pub time: i64,
    pub from: String,
    pub to: Vec<String>,
    pub subject: String,
    pub headers: BTreeMap<String, String>,
    pub body: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub html: String,
    #[serde(with = "raw_bytes")]
    pub raw: Vec<u8>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub codes: Vec<String>,
    /// Attachment bytes, indexed like `attachments`.
    #[serde(skip)]
    pub parts: Vec<Bytes>,
}

/// A captured HTTP request.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Hook {
    pub id: String,
    #[serde(with = "serde_time")]
    pub time: i64,
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: BTreeMap<String, Vec<String>>,
    pub body: String,
    pub remote: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub status: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub rule: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sms: Option<Sms>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub codes: Vec<String>,
}

/// A Beeceptor-style mock response for hook requests matching method+path.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Rule {
    pub id: String,
    #[serde(with = "serde_time")]
    pub created: i64,
    pub method: String,
    pub path: String,
    pub status: i64,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub delay_ms: i64,
}

/// Raw message bytes travel as a (lossy UTF-8) JSON string, like Go's string.
mod raw_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&String::from_utf8_lossy(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        Ok(String::deserialize(d)?.into_bytes())
    }
}
