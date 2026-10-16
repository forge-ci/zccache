#![allow(clippy::missing_errors_doc)]

pub mod daemon_mgmt;

use serde::{Deserialize, Serialize};
use zccache_core::NormalizedPath;
use zccache_download::{DownloadDaemonStatus, DownloadOptions, DownloadStatus};

/// Wire version of the download-daemon protocol.
///
/// v2 (zccache#1948): message bodies are JSON (serde_json) instead of bincode 1
/// (RUSTSEC-2025-0141). These are tiny control messages on a cold path, so the
/// simplest self-describing codec is the right one. A v1 peer's bincode body is
/// not valid JSON and fails to decode with [`ProtocolError::Codec`], so a
/// mixed-version client/daemon pair errors cleanly instead of mis-decoding.
pub const PROTOCOL_VERSION: u32 = 2;

/// Largest message payload accepted by the download daemon protocol.
///
/// Download protocol messages contain control metadata rather than artifact
/// bytes. Keeping this finite prevents a peer-controlled length prefix from
/// retaining an unbounded IPC read buffer.
pub const MAX_MESSAGE_SIZE: usize = 1024 * 1024;

/// Errors produced while framing or decoding download daemon messages.
#[derive(Debug)]
pub enum ProtocolError {
    /// The payload could not be serialized or decoded.
    Codec(serde_json::Error),
    /// A peer announced, or an encoder produced, a payload beyond the cap.
    MessageTooLarge { size: usize, max: usize },
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Codec(error) => error.fmt(formatter),
            Self::MessageTooLarge { size, max } => {
                write!(
                    formatter,
                    "download protocol message too large: {size} bytes (max {max})"
                )
            }
        }
    }
}

impl std::error::Error for ProtocolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Codec(error) => Some(error),
            Self::MessageTooLarge { .. } => None,
        }
    }
}

impl From<serde_json::Error> for ProtocolError {
    fn from(error: serde_json::Error) -> Self {
        Self::Codec(error)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Request {
    Ping,
    Status,
    Shutdown,
    DownloadAttach {
        url: String,
        destination: NormalizedPath,
        options: DownloadOptions,
    },
    DownloadStatus,
    DownloadWait {
        timeout_ms: Option<u64>,
    },
    DownloadCancel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Response {
    Pong,
    Status(DownloadDaemonStatus),
    ShuttingDown,
    DownloadAttached {
        download_id: String,
        initiator: bool,
        status: DownloadStatus,
    },
    DownloadStatusResult {
        status: DownloadStatus,
    },
    DownloadFinished {
        status: DownloadStatus,
    },
    DownloadCancelled {
        status: DownloadStatus,
    },
    Error {
        message: String,
    },
}

pub fn encode_message<T: Serialize>(msg: &T) -> Result<Vec<u8>, ProtocolError> {
    let payload = serde_json::to_vec(msg)?;
    ensure_message_size(payload.len())?;
    let mut out = Vec::with_capacity(4 + payload.len());
    // The 1 MiB cap above is well within the u32 length prefix.
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn decode_message<T: serde::de::DeserializeOwned>(
    buf: &mut bytes::BytesMut,
) -> Result<Option<T>, ProtocolError> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    ensure_message_size(len)?;
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let payload = buf.split_to(4 + len).freeze();
    let msg = serde_json::from_slice::<T>(&payload[4..])?;
    Ok(Some(msg))
}

fn ensure_message_size(size: usize) -> Result<(), ProtocolError> {
    if size > MAX_MESSAGE_SIZE {
        return Err(ProtocolError::MessageTooLarge {
            size,
            max: MAX_MESSAGE_SIZE,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_limit_payload_encodes_and_decodes() {
        // A JSON string adds two quote bytes around its contents.
        let message = "a".repeat(MAX_MESSAGE_SIZE - 2);
        let encoded = encode_message(&message).expect("payload at the cap encodes");
        assert_eq!(encoded.len() - 4, MAX_MESSAGE_SIZE);

        let mut buf = bytes::BytesMut::from(encoded.as_slice());
        let decoded: Option<String> = decode_message(&mut buf).expect("payload at the cap decodes");
        assert_eq!(decoded, Some(message));
        assert!(buf.is_empty());
    }

    #[test]
    fn oversize_payload_is_rejected_by_both_encoder_and_decoder() {
        let message = "a".repeat(MAX_MESSAGE_SIZE);
        assert!(matches!(
            encode_message(&message),
            Err(ProtocolError::MessageTooLarge { .. })
        ));

        let mut buf = bytes::BytesMut::from(&(MAX_MESSAGE_SIZE as u32 + 1).to_le_bytes()[..]);
        assert!(matches!(
            decode_message::<String>(&mut buf),
            Err(ProtocolError::MessageTooLarge {
                size,
                max: MAX_MESSAGE_SIZE,
            }) if size == MAX_MESSAGE_SIZE + 1
        ));
        assert_eq!(buf.len(), 4, "oversize prefix remains unconsumed");
    }

    #[test]
    fn incomplete_frame_waits_without_consuming_its_prefix() {
        let mut buf = bytes::BytesMut::new();
        buf.extend_from_slice(&4_u32.to_le_bytes());
        buf.extend_from_slice(&[0x00, 0x00]);

        let decoded: Option<String> = decode_message(&mut buf).expect("incomplete frame waits");
        assert_eq!(decoded, None);
        assert_eq!(buf.len(), 6);
    }

    #[test]
    fn every_request_and_response_round_trips() {
        let requests = vec![
            Request::Ping,
            Request::Status,
            Request::Shutdown,
            Request::DownloadAttach {
                url: "https://example.invalid/a.tar".into(),
                destination: NormalizedPath::from("/tmp/a.tar"),
                options: DownloadOptions {
                    force: true,
                    max_connections: Some(4),
                    min_segment_size: Some(1 << 20),
                    allow_insecure_http: true,
                },
            },
            Request::DownloadStatus,
            Request::DownloadWait {
                timeout_ms: Some(1500),
            },
            Request::DownloadCancel,
        ];
        for request in requests {
            let mut buf = bytes::BytesMut::from(encode_message(&request).unwrap().as_slice());
            let back: Option<Request> = decode_message(&mut buf).unwrap();
            assert_eq!(back, Some(request));
        }
        let status = DownloadStatus {
            phase: zccache_download::DownloadPhase::Downloading,
            total_bytes: Some(10),
            downloaded_bytes: 5,
            percentage: Some(50.0),
            active_clients: 2,
            destination: NormalizedPath::from("/tmp/a.tar"),
            source_url: "https://example.invalid/a.tar".into(),
            error: None,
        };
        let responses = vec![
            Response::Pong,
            Response::ShuttingDown,
            Response::DownloadAttached {
                download_id: "id".into(),
                initiator: true,
                status: status.clone(),
            },
            Response::DownloadFinished { status },
            Response::Error {
                message: "boom".into(),
            },
        ];
        for response in responses {
            let mut buf = bytes::BytesMut::from(encode_message(&response).unwrap().as_slice());
            let back: Option<Response> = decode_message(&mut buf).unwrap();
            assert_eq!(back, Some(response));
        }
    }

    /// A v1 peer sends a bincode body; it is not JSON, so it must surface as a
    /// codec error rather than decode into some other message.
    #[test]
    fn legacy_bincode_body_is_a_codec_error() {
        let body = 0u32.to_le_bytes(); // bincode `Request::Ping`
        let mut buf = bytes::BytesMut::new();
        buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
        buf.extend_from_slice(&body);
        assert!(matches!(
            decode_message::<Request>(&mut buf),
            Err(ProtocolError::Codec(_))
        ));
    }
}
