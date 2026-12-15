use crate::{Result, RuntimeError};
use quip_types::MAX_FRAME_BYTES;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

pub(crate) async fn read_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> Result<Option<Vec<u8>>> {
    let mut output = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if output.is_empty() {
                Ok(None)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "incomplete local protocol frame",
                )
                .into())
            };
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        if output.len().saturating_add(take) > MAX_FRAME_BYTES {
            return Err(RuntimeError::FrameTooLarge);
        }
        output.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline.is_some() {
            output.pop();
            return Ok(Some(output));
        }
    }
}

pub(crate) async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &impl serde::Serialize,
) -> Result<()> {
    write_encoded(writer, &encode_frame(value)?).await
}

/// `value` as one frame, newline included, within the frame limit.
pub(crate) fn encode_frame(value: &impl serde::Serialize) -> Result<Vec<u8>> {
    let mut output = CappedBuffer {
        bytes: Vec::new(),
        exceeded: false,
    };
    let serialized = serde_json::to_writer(&mut output, value);
    if output.exceeded {
        return Err(RuntimeError::FrameTooLarge);
    }
    serialized?;
    output.bytes.push(b'\n');
    Ok(output.bytes)
}

/// Writes a frame from [`encode_frame`].
pub(crate) async fn write_encoded(
    writer: &mut (impl AsyncWrite + Unpin),
    frame: &[u8],
) -> Result<()> {
    writer.write_all(frame).await?;
    writer.flush().await?;
    Ok(())
}

struct CappedBuffer {
    bytes: Vec<u8>,
    exceeded: bool,
}

impl std::io::Write for CappedBuffer {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(buffer.len()) >= MAX_FRAME_BYTES {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "local frame limit exceeded",
            ));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn fragmented_unicode_frames_and_incomplete_eof() {
        let (mut sender, receiver) = tokio::io::duplex(16);
        let task = tokio::spawn(async move {
            for byte in "{\"text\":\"λ\u{2028}終\"}\nsecond".as_bytes() {
                sender.write_all(&[*byte]).await.unwrap();
            }
        });
        let mut reader = BufReader::new(receiver);
        let first = read_frame(&mut reader).await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&first).unwrap()["text"],
            "λ\u{2028}終"
        );
        assert!(matches!(
            read_frame(&mut reader).await,
            Err(RuntimeError::Io(_))
        ));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn the_frame_limit_includes_the_newline_on_both_paths() {
        for size in [MAX_FRAME_BYTES - 1, MAX_FRAME_BYTES] {
            // Two JSON quotes and the frame terminator.
            let text = "x".repeat(size - 3);
            let frame = encode_frame(&text).unwrap();
            assert_eq!(frame.len(), size);
            let mut input = frame.as_slice();
            assert_eq!(
                read_frame(&mut input).await.unwrap().unwrap(),
                &frame[..size - 1]
            );
            assert!(input.is_empty());
        }
        let text = "x".repeat(MAX_FRAME_BYTES - 2);
        assert!(matches!(
            encode_frame(&text),
            Err(RuntimeError::FrameTooLarge)
        ));
        let mut frame = serde_json::to_vec(&text).unwrap();
        assert_eq!(frame.len(), MAX_FRAME_BYTES);
        frame.push(b'\n');
        assert!(matches!(
            read_frame(&mut frame.as_slice()).await,
            Err(RuntimeError::FrameTooLarge)
        ));
    }

    #[tokio::test]
    async fn rejects_an_unterminated_oversized_frame() {
        let input = vec![b'x'; MAX_FRAME_BYTES + 1];
        let mut reader = BufReader::new(input.as_slice());
        assert!(matches!(
            read_frame(&mut reader).await,
            Err(RuntimeError::FrameTooLarge)
        ));
    }

    #[tokio::test]
    async fn stops_serialization_before_unbounded_output_and_sends_nothing() {
        struct Endless;
        impl serde::Serialize for Endless {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                use serde::ser::SerializeSeq;
                let mut sequence = serializer.serialize_seq(None)?;
                loop {
                    sequence.serialize_element(&"x".repeat(4096))?;
                }
            }
        }
        let mut wire = Vec::new();
        assert!(matches!(
            write_frame(&mut wire, &Endless).await,
            Err(RuntimeError::FrameTooLarge)
        ));
        assert!(wire.is_empty());
    }
}
