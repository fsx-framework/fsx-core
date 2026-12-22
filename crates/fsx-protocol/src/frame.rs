// SPDX-License-Identifier: GPL-3.0-only
//! Length-prefixed frames: a four-byte unsigned big-endian payload length
//! followed by exactly that many bytes. The length is checked before any
//! payload buffer is allocated.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    ZeroLength,
    TooLarge,
}

impl FrameError {
    pub fn code(self) -> &'static str {
        match self {
            FrameError::ZeroLength => "ZERO_LENGTH",
            FrameError::TooLarge => "TOO_LARGE",
        }
    }
}

/// Incremental decoder. Handles split headers, split bodies and several
/// frames in one read.
#[derive(Debug)]
pub struct Decoder {
    max_frame: usize,
    header: [u8; 4],
    header_len: usize,
    body: Option<Vec<u8>>,
    body_len: usize,
    completed: u64,
}

impl Decoder {
    pub fn new(max_frame: usize) -> Self {
        Decoder {
            max_frame,
            header: [0; 4],
            header_len: 0,
            body: None,
            body_len: 0,
            completed: 0,
        }
    }

    /// Tighten the limit after negotiation. A limit can never grow.
    pub fn tighten(&mut self, max_frame: usize) {
        self.max_frame = self.max_frame.min(max_frame);
    }

    /// True while a frame has started but not finished.
    pub fn mid_frame(&self) -> bool {
        self.header_len > 0
    }

    /// Count of frames completed so far.
    pub fn completed(&self) -> u64 {
        self.completed
    }

    /// Append bytes and move every complete payload into `out`.
    pub fn push(&mut self, mut data: &[u8], out: &mut Vec<Vec<u8>>) -> Result<(), FrameError> {
        while !data.is_empty() {
            match self.body.as_mut() {
                None => {
                    let take = (4 - self.header_len).min(data.len());
                    self.header[self.header_len..self.header_len + take]
                        .copy_from_slice(&data[..take]);
                    self.header_len += take;
                    data = &data[take..];
                    if self.header_len == 4 {
                        let len = u32::from_be_bytes(self.header) as usize;
                        if len == 0 {
                            return Err(FrameError::ZeroLength);
                        }
                        if len > self.max_frame {
                            return Err(FrameError::TooLarge);
                        }
                        self.body_len = len;
                        self.body = Some(Vec::with_capacity(len));
                    }
                }
                Some(body) => {
                    let take = (self.body_len - body.len()).min(data.len());
                    body.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    if body.len() == self.body_len {
                        out.push(self.body.take().unwrap_or_default());
                        self.header_len = 0;
                        self.body_len = 0;
                        self.completed += 1;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Prefix a payload with its length after checking the limit.
pub fn encode(payload: &[u8], max_frame: usize) -> Result<Vec<u8>, FrameError> {
    if payload.is_empty() {
        return Err(FrameError::ZeroLength);
    }
    if payload.len() > max_frame {
        return Err(FrameError::TooLarge);
    }
    let mut frame = Vec::with_capacity(payload.len() + 4);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}
