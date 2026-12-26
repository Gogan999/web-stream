//! Signaling and pairing messages, as specified in `docs/dev/signaling.md`.

use serde::{Deserialize, Serialize};

/// Host -> browser on `/ws`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostSignal {
    /// First message after the upgrade; `ice_servers` feeds `RTCConfiguration.iceServers` and is
    /// usually empty.
    Welcome {
        ice_servers: Vec<IceServer>,
        /// Which PC this is, whatever its address or name: 32 lowercase hex digits. Left out by a
        /// host that has no CA of its own, and by versions before this field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        /// What this host can do that a browser has to know before media starts, so it can tell an
        /// older host in time. Empty is left out.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
    },
    /// Sent right after `welcome` and after every `restart`.
    Offer {
        sdp: String,
    },
    Error {
        code: String,
        message: String,
    },
    Bye {
        reason: ByeReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ByeReason {
    /// A newer connection took over; only one session is live.
    Replaced,
    HostShutdown,
    /// This device's pairing was revoked.
    Revoked,
}

/// Browser -> host on `/ws`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientSignal {
    Answer {
        sdp: String,
    },
    /// Optional; spelled like `RTCIceCandidateInit`.
    Candidate {
        candidate: String,
        #[serde(rename = "sdpMid", default)]
        sdp_mid: Option<String>,
        #[serde(rename = "sdpMLineIndex", default)]
        sdp_mline_index: Option<u16>,
    },
    /// Ask for a fresh offer, e.g. after ICE failure.
    Restart,
    /// The peer connection is up and its `control` channel open: the browser is about to close this
    /// socket, and the session goes on over the peer connection alone.
    Handoff,
}

/// One `RTCIceServer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

/// `GET /api/session` response (200 or 401).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub paired: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

/// `POST /api/pair/start` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairStart {
    pub device_name: String,
    /// Pairing from a page on another origin (a saved-PC list).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub want_token: bool,
}

/// `POST /api/pair/start` 200 response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairStarted {
    pub pairing_id: String,
    /// Seconds.
    pub expires_in: u32,
}

/// `POST /api/pair/confirm` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairConfirm {
    pub pairing_id: String,
    pub code: String,
    /// Return the device token in the body instead of a cookie.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub want_token: bool,
}

/// `POST /api/pair/link` body: the secret from the pairing link (QR code) the host shows while
/// pairing is open, instead of a code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairLink {
    pub link: String,
    pub device_name: String,
    /// Return the device token in the body instead of a cookie.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub want_token: bool,
}

/// `POST /api/pair/confirm` (and `/api/pair/link`) 200 response; the `__Host-ws_device` cookie is
/// set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairConfirmed {
    pub paired: bool,
    /// The device token, when the request asked for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// Error body on 403/410/429 from the pairing API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    /// `pairing_closed`, `locked`, `busy`, `bad_code`, `expired` or `rate_limited`.
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts_left: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_signals_match_doc() {
        let welcome = HostSignal::Welcome {
            ice_servers: vec![],
            host_id: None,
            features: vec![],
        };
        // Also what hosts before `host_id` and `features` send.
        let json = r#"{"type":"welcome","ice_servers":[]}"#;
        assert_eq!(serde_json::to_string(&welcome).unwrap(), json);
        assert_eq!(serde_json::from_str::<HostSignal>(json).unwrap(), welcome);
        let welcome = HostSignal::Welcome {
            ice_servers: vec![],
            host_id: Some("0123456789abcdef0123456789abcdef".into()),
            features: vec!["some-feature".into()],
        };
        let json = r#"{"type":"welcome","ice_servers":[],"host_id":"0123456789abcdef0123456789abcdef","features":["some-feature"]}"#;
        assert_eq!(serde_json::to_string(&welcome).unwrap(), json);
        assert_eq!(serde_json::from_str::<HostSignal>(json).unwrap(), welcome);
        let bye = HostSignal::Bye {
            reason: ByeReason::HostShutdown,
        };
        assert_eq!(
            serde_json::to_string(&bye).unwrap(),
            r#"{"type":"bye","reason":"host_shutdown"}"#
        );
    }

    #[test]
    fn browser_candidate_parses() {
        let json =
            r#"{"type":"candidate","candidate":"candidate:1","sdpMid":"0","sdpMLineIndex":0}"#;
        let msg: ClientSignal = serde_json::from_str(json).unwrap();
        assert_eq!(
            msg,
            ClientSignal::Candidate {
                candidate: "candidate:1".into(),
                sdp_mid: Some("0".into()),
                sdp_mline_index: Some(0),
            }
        );
        assert_eq!(serde_json::to_string(&msg).unwrap(), json);
        let restart: ClientSignal = serde_json::from_str(r#"{"type":"restart"}"#).unwrap();
        assert_eq!(restart, ClientSignal::Restart);
        let handoff: ClientSignal = serde_json::from_str(r#"{"type":"handoff"}"#).unwrap();
        assert_eq!(handoff, ClientSignal::Handoff);
    }

    #[test]
    fn pairing_error_shape() {
        let e: ApiError =
            serde_json::from_str(r#"{"error":"bad_code","attempts_left":2}"#).unwrap();
        assert_eq!(e.attempts_left, Some(2));
    }
}
