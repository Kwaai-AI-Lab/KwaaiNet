//! The far end of a daemon-forwarded stream (STREAM_HANDLER).
//!
//! When the daemon forwards a stream to a registered handler, it sends:
//! 1. StreamInfo (varint-framed protobuf) - peer_id, addr, protocol
//! 2. The actual protocol stream data
//!
//! [`parse_stream_info`] reads the first so the handler is left at the second.

use crate::error::{Error, Result};
use crate::protocol::p2pd::StreamInfo;
use prost::Message;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tracing::{debug, trace};

/// Parse StreamInfo from the beginning of a daemon-forwarded stream
///
/// The daemon sends StreamInfo as a varint-framed protobuf message before
/// forwarding the actual protocol stream.
pub async fn parse_stream_info(stream: &mut TcpStream) -> Result<StreamInfo> {
    // Read varint length prefix
    let mut len_bytes = Vec::new();
    let mut byte = [0u8; 1];

    // Read varint byte by byte (max 10 bytes for u64)
    for _ in 0..10 {
        stream.read_exact(&mut byte).await?;
        len_bytes.push(byte[0]);

        // Check if this is the last byte (MSB is 0)
        if byte[0] & 0x80 == 0 {
            break;
        }
    }

    // Decode varint
    let mut cursor = &len_bytes[..];
    let len = match unsigned_varint::io::read_u64(&mut cursor) {
        Ok(l) => l as usize,
        Err(e) => return Err(Error::Protocol(format!("Failed to decode varint: {}", e))),
    };

    // Sanity check
    if len > 10 * 1024 * 1024 {
        // 10MB max
        return Err(Error::Protocol(format!(
            "StreamInfo too large: {} bytes",
            len
        )));
    }

    trace!("Reading StreamInfo ({} bytes)", len);

    // Read StreamInfo payload
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await?;

    // Decode protobuf
    let stream_info = StreamInfo::decode(&payload[..])
        .map_err(|e| Error::Protocol(format!("Failed to decode StreamInfo: {}", e)))?;

    debug!(
        "StreamInfo: proto={}, peer_len={}, addr_len={}",
        stream_info.proto,
        stream_info.peer.len(),
        stream_info.addr.len()
    );

    Ok(stream_info)
}
