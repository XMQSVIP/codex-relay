use super::{Frame, Rpc};
use crate::error::{Error, Result};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest,
    protocol::{Message, WebSocketConfig},
};
async fn write_line(writer: &mut (impl AsyncWrite + Unpin), frame: Frame) -> std::io::Result<()> {
    #[cfg(test)]
    let mut capture = crate::wire_capture::recording().then(Vec::new);
    match frame {
        Frame::Text(text) => {
            writer.write_all(text.as_bytes()).await?;
            #[cfg(test)]
            if let Some(buffer) = &mut capture {
                *buffer = text.into_bytes();
            }
        }
        Frame::Chunks(mut chunks) => loop {
            match chunks.recv().await {
                Some(chunk) if chunk.is_empty() => break,
                Some(chunk) => {
                    writer.write_all(&chunk).await?;
                    #[cfg(test)]
                    if let Some(buffer) = &mut capture {
                        buffer.extend_from_slice(&chunk);
                    }
                }
                // Never append another request to an incomplete JSON line.
                None => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            }
        },
    }
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    #[cfg(test)]
    if let Some(buffer) = capture {
        crate::wire_capture::record_rpc(std::str::from_utf8(&buffer).unwrap());
    }
    Ok(())
}

const LINE_CHUNK: usize = 256 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Line {
    Eof,
    InputEcho,
    Message,
}

// Visit a large echo without allocating a second, contiguous copy. Keep all
// the original bytes until the complete JSON envelope (including any late id)
// has been validated. The reader has checked UTF-8 even in ignored fields.
fn input_echo(chunks: &[Vec<u8>]) -> bool {
    struct Parts<'a> {
        chunks: std::slice::Iter<'a, Vec<u8>>,
        current: &'a [u8],
    }
    impl std::io::Read for Parts<'_> {
        fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
            while self.current.is_empty() {
                let Some(chunk) = self.chunks.next() else {
                    return Ok(0);
                };
                self.current = chunk;
            }
            std::io::Read::read(&mut self.current, dst)
        }
    }
    let reader = std::io::BufReader::new(Parts {
        chunks: chunks.iter(),
        current: &[],
    });
    serde_json::from_reader(reader)
        .as_ref()
        .is_ok_and(super::dispatch::EchoHeader::is_input_echo)
}

// Repeated reallocations of a growing Vec leave large free regions on macOS.
// Reuse short lines and accumulate larger ones in fixed-size chunks.
async fn read_line(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Line> {
    line.clear();
    let maximum = max_bytes.saturating_add(2); // optional CRLF
    let mut chunks = Vec::new();
    let mut total = 0;
    loop {
        let length = (LINE_CHUNK - line.len()).min(maximum - total);
        let mut source = (&mut *reader).take(length as u64);
        let n = source.read_until(b'\n', line).await?;
        total += n;
        if n < length || total == maximum || line.ends_with(b"\n") {
            break;
        }
        // Serde skips ignored JSON strings without checking their UTF-8.
        // Carry at most three unfinished bytes over to the next chunk.
        let mut next = Vec::with_capacity(LINE_CHUNK);
        if let Err(error) = std::str::from_utf8(line) {
            if error.error_len().is_some() {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            next.extend_from_slice(&line[error.valid_up_to()..]);
            line.truncate(error.valid_up_to());
        }
        chunks.push(std::mem::replace(line, next));
    }
    if total == 0 {
        return Ok(Line::Eof);
    }
    if !chunks.is_empty() {
        std::str::from_utf8(line).map_err(|_| std::io::ErrorKind::InvalidData)?;
        chunks.push(std::mem::take(line));
        // Do not bypass the bounded transport's frame check, even for echoes.
        if total > super::MAX_BYTES + 2 && total <= max_bytes && input_echo(&chunks) {
            return Ok(Line::InputEcho);
        }
        let mut joined = Vec::with_capacity(total);
        for chunk in chunks {
            joined.extend_from_slice(&chunk);
        }
        *line = joined;
    }
    Ok(Line::Message)
}

impl Rpc {
    pub fn from_io<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::from_io_with_limit(reader, writer, usize::MAX)
    }

    pub(crate) fn from_io_with_limit<R, W>(reader: R, writer: W, max_bytes: usize) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (rpc, mut outgoing) = Self::with_limit(max_bytes);
        let read_rpc = rpc.clone();
        let write_rpc = rpc.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            let mut line = Vec::new();
            loop {
                tokio::select! {
                    _ = read_rpc.inner.cancel.cancelled() => break,
                    next = read_line(&mut reader, &mut line, max_bytes) => match next {
                        Ok(Line::Eof) | Err(_) => break,
                        Ok(Line::InputEcho) => continue,
                        Ok(Line::Message) => {}
                    },
                }
                let Ok(text) = std::str::from_utf8(&line) else {
                    break;
                };
                let text = text.strip_suffix('\n').unwrap_or(text);
                if read_rpc
                    .receive(text.strip_suffix('\r').unwrap_or(text))
                    .is_err()
                {
                    break;
                }
                if line.capacity() > LINE_CHUNK {
                    line = Vec::new();
                }
            }
            read_rpc.close();
        });
        tokio::spawn(async move {
            let mut writer = writer;
            loop {
                let frame = tokio::select! {
                    _ = write_rpc.inner.cancel.cancelled() => break,
                    next = outgoing.recv() => match next {
                        Some(frame) => frame,
                        None => break,
                    },
                };
                tokio::select! {
                    _ = write_rpc.inner.cancel.cancelled() => break,
                    result = tokio::time::timeout(Duration::from_secs(10), write_line(&mut writer, frame)) => {
                        if !matches!(result, Ok(Ok(()))) {
                            break;
                        }
                    },
                }
            }
            write_rpc.close();
        });
        rpc
    }

    pub async fn connect(endpoint: &str, token: &str) -> Result<Self> {
        let url =
            url::Url::parse(endpoint).map_err(|_| Error::new("RPC_ENDPOINT", "原生地址无效。"))?;
        if url.scheme() != "ws"
            || url.host_str() != Some("127.0.0.1")
            || url.port().is_none()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(Error::new(
                "RPC_ENDPOINT",
                "原生连接必须使用明确的本机端口。",
            ));
        }
        if token.len() < 32
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(Error::new("RPC_CREDENTIAL", "原生连接凭据无效。"));
        }
        let mut request = endpoint
            .into_client_request()
            .map_err(|_| Error::new("RPC_ENDPOINT", "原生地址无效。"))?;
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        let config = WebSocketConfig::default()
            .max_message_size(Some(super::MAX_BYTES))
            .max_frame_size(Some(super::MAX_BYTES));
        let (socket, _) = tokio::time::timeout(
            Duration::from_secs(3),
            tokio_tungstenite::connect_async_with_config(request, Some(config), true),
        )
        .await
        .map_err(|_| Error::new("RPC_CONNECT", "原生连接超时。"))?
        .map_err(|_| Error::new("RPC_CONNECT", "原生认证连接失败。"))?;
        let (mut writer, mut reader) = socket.split();
        let (rpc, mut outgoing) = Self::new();
        let read_rpc = rpc.clone();
        let write_rpc = rpc.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = read_rpc.inner.cancel.cancelled() => break,
                    next = reader.next() => match next {
                        Some(Ok(Message::Text(text))) if read_rpc.receive(&text).is_ok() => {},
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                        _ => break,
                    },
                }
            }
            read_rpc.close();
        });
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = write_rpc.inner.cancel.cancelled() => break,
                    next = outgoing.recv() => match next {
                        Some(Frame::Text(value)) => {
                            if tokio::time::timeout(Duration::from_secs(10), writer.send(Message::Text(value.into()))).await.map_or(true, |v| v.is_err()) {
                                break;
                            }
                        },
                        _ => break,
                    },
                }
            }
            let _ = writer.close().await;
            write_rpc.close();
        });
        Ok(rpc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn large_echo_skips_assembly_and_leaves_the_next_line_intact() {
        let mut source = Vec::with_capacity(super::super::MAX_BYTES + 512);
        source.extend_from_slice(br#"{"method":"rawResponseItem/completed","params":{"item":{"image_url":"data:image/png;base64,"#);
        source.resize(LINE_CHUNK - 1, b'A');
        source.extend_from_slice("界".as_bytes());
        source.resize(super::super::MAX_BYTES + 1, b'A');
        source.extend_from_slice(b"\"},\"turnId\":\"auto-compact-1\"}}\r\n");
        let len = source.len();
        source.extend_from_slice(b"{\"id\":2,\"result\":{}}\n");
        let mut reader = source.as_slice();
        let mut line = Vec::new();
        assert_eq!(
            read_line(&mut reader, &mut line, usize::MAX).await.unwrap(),
            Line::InputEcho
        );
        assert!(line.capacity() <= LINE_CHUNK);
        assert_eq!(
            read_line(&mut reader, &mut line, usize::MAX).await.unwrap(),
            Line::Message
        );
        assert_eq!(line, &source[len..]);
        let mut bounded = source.as_slice();
        assert_eq!(
            read_line(&mut bounded, &mut line, super::super::MAX_BYTES)
                .await
                .unwrap(),
            Line::Message
        );
        assert_eq!(line.len(), super::super::MAX_BYTES + 2);

        source[LINE_CHUNK] = 0xff;
        let mut invalid = source.as_slice();
        let error = read_line(&mut invalid, &mut line, usize::MAX)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn echo_detection_requires_a_complete_notification_without_an_id() {
        let head =
            br#"{"method":"rawResponseItem/completed","params":{"turnId":"auto-compact-1","item":"#;
        let echo =
            |item: &[u8], tail: &[u8]| input_echo(&[head.to_vec(), item.to_vec(), tail.to_vec()]);
        assert!(echo(b"{}", b"}}"));
        assert!(!echo(b"{}", br#"},"id":42}"#));
        assert!(!echo(b"{}", br#"},"id":null}"#));
        assert!(!echo(b"{}", b"}} garbage"));
        assert!(!echo(b"{}", b"}"));
    }
}
