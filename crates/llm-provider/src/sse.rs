// SPDX-License-Identifier: AGPL-3.0-only

use crate::error::ProtocolErrorDetail;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseFrame {
    Event {
        event_type: Option<String>,
        data: String,
        id: Option<String>,
    },
    Done,
}

#[derive(Debug)]
pub struct SseDecoder {
    max_event_bytes: usize,
    line_buf: Vec<u8>,
    pending_cr: bool,
    seen_first_line: bool,
    event_type: Option<String>,
    event_id: Option<String>,
    data_lines: Vec<String>,
    event_bytes: usize,
}

impl SseDecoder {
    #[must_use]
    pub fn new(max_event_bytes: usize) -> Self {
        Self {
            max_event_bytes: max_event_bytes.max(1024),
            line_buf: Vec::new(),
            pending_cr: false,
            seen_first_line: false,
            event_type: None,
            event_id: None,
            data_lines: Vec::new(),
            event_bytes: 0,
        }
    }

    pub fn push_chunk(&mut self, chunk: &[u8]) -> Result<Vec<SseFrame>, ProtocolErrorDetail> {
        let mut frames = Vec::new();
        for &byte in chunk {
            if self.pending_cr {
                self.pending_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if byte == b'\r' {
                self.flush_line(&mut frames)?;
                self.pending_cr = true;
            } else if byte == b'\n' {
                self.flush_line(&mut frames)?;
            } else {
                self.line_buf.push(byte);
                if self.event_bytes.saturating_add(self.line_buf.len()) > self.max_event_bytes {
                    return Err(ProtocolErrorDetail::SseBufferOverflow {
                        limit_bytes: self.max_event_bytes,
                    });
                }
            }
        }
        Ok(frames)
    }

    pub fn finish(&mut self) -> Result<Vec<SseFrame>, ProtocolErrorDetail> {
        let mut frames = Vec::new();
        self.pending_cr = false;
        if !self.line_buf.is_empty() {
            self.flush_line(&mut frames)?;
        }
        self.dispatch_event(&mut frames);
        Ok(frames)
    }

    fn flush_line(&mut self, frames: &mut Vec<SseFrame>) -> Result<(), ProtocolErrorDetail> {
        let raw_line = std::mem::take(&mut self.line_buf);
        let decoded = std::str::from_utf8(&raw_line).map_err(ProtocolErrorDetail::InvalidUtf8)?;
        let line = if self.seen_first_line {
            decoded
        } else {
            self.seen_first_line = true;
            decoded.strip_prefix('\u{feff}').unwrap_or(decoded)
        };

        if line.is_empty() {
            self.dispatch_event(frames);
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }

        let (field, raw_value) = match line.split_once(':') {
            Some((name, rest)) => (name, rest.strip_prefix(' ').unwrap_or(rest)),
            None => (line, ""),
        };

        match field {
            "data" => {
                let next_size = self
                    .event_bytes
                    .saturating_add(raw_value.len())
                    .saturating_add(1);
                if next_size > self.max_event_bytes {
                    return Err(ProtocolErrorDetail::SseBufferOverflow {
                        limit_bytes: self.max_event_bytes,
                    });
                }
                self.event_bytes = next_size;
                self.data_lines.push(raw_value.to_owned());
            }
            "event" => {
                let next_size = self.event_bytes.saturating_add(raw_value.len());
                if next_size > self.max_event_bytes {
                    return Err(ProtocolErrorDetail::SseBufferOverflow {
                        limit_bytes: self.max_event_bytes,
                    });
                }
                self.event_bytes = next_size;
                self.event_type = Some(raw_value.to_owned());
            }
            "id" if !raw_value.contains('\0') => {
                self.event_id = Some(raw_value.to_owned());
            }
            _ => {}
        }
        Ok(())
    }

    fn dispatch_event(&mut self, frames: &mut Vec<SseFrame>) {
        if self.data_lines.is_empty() {
            self.event_type = None;
            self.event_id = None;
            self.event_bytes = 0;
            return;
        }
        let data = self.data_lines.join("\n");
        let event_type = self.event_type.take();
        let id = self.event_id.take();
        self.data_lines.clear();
        self.event_bytes = 0;

        if data.trim() == "[DONE]" {
            frames.push(SseFrame::Done);
        } else {
            frames.push(SseFrame::Event {
                event_type,
                data,
                id,
            });
        }
    }
}
