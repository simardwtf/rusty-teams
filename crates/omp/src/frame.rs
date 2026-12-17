//! Decoder for omp RPC stdout frames, including protocol v2 `rpc_chunk`
//! reassembly.

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::Value;

/// Largest single stdout frame omp emits.
pub const MAX_FRAME_BYTES: usize = 1_048_576;
/// Largest reassembled chunked response accepted.
pub const MAX_REASSEMBLED_BYTES: usize = 67_108_864;

/// Cap on speculative preallocation from an (untrusted) declared length.
const MAX_PREALLOC: usize = 4 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("invalid JSON frame: {0}")]
    Json(#[from] serde_json::Error),
    #[error("reassembled frame is not valid UTF-8")]
    InvalidUtf8,
    #[error("chunk sequence interleaved or interrupted")]
    ChunkInterleaved,
    #[error("chunk index out of order")]
    ChunkOutOfOrder,
    #[error("chunk length or count does not match the declaration")]
    ChunkLength,
    #[error("frame exceeds the size limit")]
    TooLarge,
    #[error("invalid base64 in chunk data")]
    Base64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Chunk {
    chunk_id: String,
    index: u64,
    count: u64,
    byte_length: u64,
    data: String,
}

struct Assembly {
    chunk_id: String,
    count: u64,
    byte_length: usize,
    next_index: u64,
    buf: Vec<u8>,
}

/// Two-state machine: idle, or assembling a chunk sequence.
#[derive(Default)]
pub struct FrameDecoder {
    assembling: Option<Assembly>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one stdout line (without the trailing newline). Returns
    /// `Ok(None)` for blank lines and non-final chunks. After any error the
    /// decoder is idle again.
    pub fn push_line(&mut self, line: &[u8]) -> Result<Option<Value>, FrameError> {
        let result = self.push_inner(line);
        if result.is_err() {
            self.assembling = None;
        }
        result
    }

    fn push_inner(&mut self, line: &[u8]) -> Result<Option<Value>, FrameError> {
        if line.len() > MAX_FRAME_BYTES {
            return Err(FrameError::TooLarge);
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(None);
        }
        let value: Value = serde_json::from_slice(line)?;
        if value.get("type").and_then(Value::as_str) != Some("rpc_chunk") {
            if self.assembling.is_some() {
                return Err(FrameError::ChunkInterleaved);
            }
            return Ok(Some(value));
        }
        let chunk: Chunk = serde_json::from_value(value)?;
        self.push_chunk(chunk)
    }

    fn push_chunk(&mut self, chunk: Chunk) -> Result<Option<Value>, FrameError> {
        let asm = match self.assembling.as_mut() {
            Some(asm) => {
                if asm.chunk_id != chunk.chunk_id {
                    return Err(FrameError::ChunkInterleaved);
                }
                if chunk.index != asm.next_index {
                    return Err(FrameError::ChunkOutOfOrder);
                }
                if chunk.count != asm.count || chunk.byte_length != asm.byte_length as u64 {
                    return Err(FrameError::ChunkLength);
                }
                asm
            }
            None => {
                if chunk.byte_length > MAX_REASSEMBLED_BYTES as u64 {
                    return Err(FrameError::TooLarge);
                }
                if chunk.index != 0 {
                    return Err(FrameError::ChunkOutOfOrder);
                }
                if chunk.count == 0 {
                    return Err(FrameError::ChunkLength);
                }
                let byte_length = chunk.byte_length as usize;
                self.assembling.insert(Assembly {
                    chunk_id: chunk.chunk_id,
                    count: chunk.count,
                    byte_length,
                    next_index: 0,
                    buf: Vec::with_capacity(byte_length.min(MAX_PREALLOC)),
                })
            }
        };
        if chunk.index >= asm.count {
            return Err(FrameError::ChunkOutOfOrder);
        }
        STANDARD
            .decode_vec(chunk.data.as_bytes(), &mut asm.buf)
            .map_err(|_| FrameError::Base64)?;
        if asm.buf.len() > asm.byte_length {
            return Err(FrameError::ChunkLength);
        }
        asm.next_index += 1;
        if asm.next_index < asm.count {
            return Ok(None);
        }
        let asm = self.assembling.take().expect("assembling");
        if asm.buf.len() != asm.byte_length {
            return Err(FrameError::ChunkLength);
        }
        let text = std::str::from_utf8(&asm.buf).map_err(|_| FrameError::InvalidUtf8)?;
        let value: Value = serde_json::from_str(text)?;
        if !value.is_object() {
            return Err(<serde_json::Error as serde::de::Error>::custom(
                "reassembled frame is not a JSON object",
            )
            .into());
        }
        Ok(Some(value))
    }
}
