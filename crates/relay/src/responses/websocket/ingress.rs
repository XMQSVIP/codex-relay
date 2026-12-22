//! Gate the declared payload before tungstenite reserves a complete frame.
//! All accepted headers and payloads pass through unchanged. Tungstenite still
//! handles masking, fragmentation, control frames and UTF-8 validation.
use super::{AdminState, Signal, error_event};
use crate::responses::RequestLimit;
use bytes::{Buf, Bytes, BytesMut};
use std::{io, sync::Arc};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::protocol::frame::{
    FrameHeader,
    coding::{Data, OpCode},
};
use tokio_util::codec::Decoder;

pub(super) struct Ingress {
    state: Arc<AdminState>,
    events: mpsc::Sender<Signal>,
    remaining: u64,
    discard: bool,
    fragmented: bool,
    size: u64,
    limit: Option<RequestLimit>,
}

impl Ingress {
    pub(super) fn new(state: Arc<AdminState>, events: mpsc::Sender<Signal>) -> Self {
        Self {
            state,
            events,
            remaining: 0,
            discard: false,
            fragmented: false,
            size: 0,
            limit: None,
        }
    }

    pub(super) fn take_limit(&mut self) -> RequestLimit {
        self.limit
            .take()
            .expect("each accepted data message has a body policy")
    }

    fn header(&mut self, header: FrameHeader, len: u64) -> io::Result<()> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        if header.mask.is_none() || header.rsv1 || header.rsv2 || header.rsv3 {
            return Err(invalid());
        }
        match header.opcode {
            OpCode::Control(_) if len <= 125 && header.is_final => return Ok(()),
            OpCode::Data(Data::Text | Data::Binary) if !self.fragmented => {
                self.size = 0;
                self.limit = Some(
                    self.state
                        .request_memory
                        .begin(self.state.operations.request_body_limit_mib()),
                );
            }
            OpCode::Data(Data::Continue) if self.fragmented => {}
            _ => return Err(invalid()),
        }
        self.size = self.size.checked_add(len).ok_or_else(invalid)?;
        let limit = self.limit.as_ref().ok_or_else(invalid)?;
        if let Err(error) = limit.check(self.size) {
            // A complete oversized message can be drained without allocation,
            // preserving the connection and all other active lanes. A partial
            // message already inside tungstenite cannot be resumed safely.
            if self.fragmented || !header.is_final {
                return Err(io::Error::other(error));
            }
            self.limit = None;
            self.discard = true;
            self.events
                .try_send(Signal::Event(None, error_event(error)))
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
        }
        self.fragmented = !header.is_final;
        Ok(())
    }
}

impl Decoder for Ingress {
    type Item = Bytes;
    type Error = io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> io::Result<Option<Bytes>> {
        while !src.is_empty() {
            if self.remaining == 0 {
                let mut cursor = io::Cursor::new(&src[..]);
                let Some((header, len)) =
                    FrameHeader::parse(&mut cursor).map_err(io::Error::other)?
                else {
                    return Ok(None);
                };
                self.discard = false;
                self.header(header, len)?;
                self.remaining = len
                    .checked_add(cursor.position())
                    .ok_or(io::ErrorKind::InvalidData)?;
            }
            // Never read ahead across a frame boundary: the session claims
            // the reservation when tungstenite returns the completed message.
            let n = self.remaining.min(src.len() as u64) as usize;
            self.remaining -= n as u64;
            if !self.discard {
                return Ok(Some(src.split_to(n).freeze()));
            }
            src.advance(n);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::Control;
    fn header(opcode: OpCode, is_final: bool) -> FrameHeader {
        FrameHeader {
            opcode,
            is_final,
            mask: Some([1, 2, 3, 4]),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn fragmented_messages_keep_one_policy_and_charge_all_fragments() {
        let root = tempfile::tempdir().unwrap();
        let state = AdminState::new(4317, root.path().join("accounts"), "a".repeat(64))
            .await
            .unwrap();
        let ops = &state.operations;
        let set = |size| {
            ops.set_request_body_limit(ops.snapshot()["revision"].as_u64().unwrap(), size)
                .unwrap()
        };
        let (tx, _rx) = mpsc::channel(4);
        let mut ingress = Ingress::new(state.clone(), tx);
        set(2);
        let start = header(OpCode::Data(Data::Text), false);
        let end = header(OpCode::Data(Data::Continue), true);
        ingress.header(start.clone(), 1024 * 1024).unwrap();
        set(1);
        ingress
            .header(header(OpCode::Control(Control::Ping), true), 10)
            .unwrap();
        ingress.header(end.clone(), 1024 * 1024).unwrap();
        drop(ingress.take_limit());
        ingress.header(start, 1024 * 1024).unwrap();
        let error = ingress.header(end, 1).unwrap_err();
        let error = error
            .get_ref()
            .unwrap()
            .downcast_ref::<crate::error::Error>()
            .unwrap();
        assert_eq!(error.code, "PAYLOAD_TOO_LARGE");
    }

    #[tokio::test]
    async fn oversized_header_alone_produces_a_rejection_before_buffering_payload() {
        let root = tempfile::tempdir().unwrap();
        let state = AdminState::new(4317, root.path().join("accounts"), "a".repeat(64))
            .await
            .unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let mut ingress = Ingress::new(state, tx);
        let mut bytes = Vec::new();
        header(OpCode::Data(Data::Text), true)
            .format(128 * 1024 * 1024 + 1, &mut bytes)
            .unwrap();
        let mut input = BytesMut::from(&bytes[..]);
        assert!(ingress.decode(&mut input).unwrap().is_none());
        assert!(input.is_empty());
        assert!(matches!(rx.try_recv(),Ok(Signal::Event(None, event)) if event["status"] == 413));
        assert!(ingress.discard);
    }
}
