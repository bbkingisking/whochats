//! Login attempts are journaled before admission and resumed using their original key.
use crate::stickers::Pixels;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attempt {
    pub account: String,
    pub key: String,
    pub qr: bool,
    pub operation: Option<String>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub id: String,
    pub account_id: String,
    pub kind: String,
    pub state: String,
    pub result: Value,
}
impl Operation {
    pub fn terminal(&self) -> bool {
        matches!(
            self.state.as_str(),
            "succeeded" | "failed" | "expired" | "rejected" | "cancelled" | "needs_login"
        )
    }
    pub fn label(&self) -> &'static str {
        match self.state.as_str() {
            "awaiting_scan" => "Scan with WeChat on your phone",
            "awaiting_approval" => "Confirm sign-in on your phone",
            "succeeded" => "Signed in · loading conversations…",
            "expired" => "QR code expired. Start a new sign-in when ready.",
            "rejected" => "Sign-in was declined on your phone.",
            "cancelled" => "Sign-in cancelled.",
            "failed" | "needs_login" => "Sign-in did not finish. You can try again.",
            "resuming" => "Signing in…",
            _ => "Preparing sign-in…",
        }
    }
}
#[derive(Clone, Default)]
pub struct Login {
    pub operation: Option<Operation>,
    pub qr: Option<Arc<Pixels>>,
    pub qr_matrix: Option<Arc<crate::qr::Matrix>>,
    pub generation: Option<u64>,
}

impl Login {
    pub(crate) fn clear_qr(&mut self) {
        self.qr = None;
        self.qr_matrix = None;
        self.generation = None;
    }
}
