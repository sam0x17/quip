//! One in-memory partial attachment per connection. A new request, a
//! disconnect or an idle timeout discards it without publishing any blob.
use super::*;
use tokio::sync::{Semaphore, SemaphorePermit};

// Independent of the storage permits. A stalled sender cannot block reads.
static SENDERS: Semaphore = Semaphore::const_new(4);

pub(super) struct Partial {
    id: CommandId,
    image: bool,
    total: usize,
    bytes: Vec<u8>,
    _permit: SemaphorePermit<'static>,
}

pub(super) enum Received {
    More(usize),
    Complete(Vec<u8>),
}

pub(super) fn accept(
    pending: &mut Option<Partial>,
    action: &ClientAction,
) -> std::result::Result<Received, ProtocolError> {
    let previous = pending.take();
    let ClientAction::StoreBlobPart {
        upload_id,
        image,
        offset,
        total,
        base64,
    } = action
    else {
        unreachable!("only attachment parts are accepted here")
    };
    let limit = if *image {
        MAX_UPLOAD_IMAGE_BYTES
    } else {
        MAX_STORED_TEXT_BYTES
    };
    let bad = || {
        protocol(
            ErrorCode::InvalidRequest,
            "invalid attachment part or offset",
        )
    };
    let required = total
        .checked_sub(*offset)
        .ok_or_else(bad)?
        .min(UPLOAD_PART_BYTES);
    if required == 0 || *total > limit || base64.len() != required.div_ceil(3) * 4 {
        return Err(bad());
    }
    let mut incoming = if *offset == 0 {
        drop(previous);
        Partial {
            id: *upload_id,
            image: *image,
            total: *total,
            bytes: Vec::new(),
            _permit: SENDERS.try_acquire().map_err(|_| {
                protocol(
                    ErrorCode::Busy,
                    "Attachment transfers are busy. Try the paste again.",
                )
            })?,
        }
    } else {
        previous.ok_or_else(bad)?
    };
    if incoming.id != *upload_id
        || incoming.image != *image
        || incoming.total != *total
        || incoming.bytes.len() != *offset
    {
        return Err(bad());
    }
    base64::engine::general_purpose::STANDARD
        .decode_vec(base64, &mut incoming.bytes)
        .map_err(|_| bad())?;
    let received = incoming.bytes.len();
    if received != *offset + required {
        return Err(bad());
    }
    if received == *total {
        return Ok(Received::Complete(incoming.bytes));
    }
    *pending = Some(incoming);
    Ok(Received::More(received))
}

#[cfg(all(test, feature = "client"))]
#[tokio::test]
async fn large_attachment_round_trip_and_disconnected_partial_upload() {
    use crate::{
        Client,
        prompt::{Attachment, UserPrompt},
    };
    use std::io::Read;
    let root = tempfile::Builder::new()
        .prefix("quip-attach")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    let (quit, stop) = oneshot::channel();
    let service = tokio::spawn(serve(paths.clone(), async {
        let _ = stop.await;
    }));
    let mut sender = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(client) = Client::connect(&paths).await {
                return client;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    let mut input = b"\x89PNG\r\n\x1a\n".to_vec();
    input.resize(8 * 1024 * 1024 + 23, 15);
    let file = Attachment::image("photo".into(), input.clone()).unwrap();
    let (_, uploads) = UserPrompt::new("photo".into(), vec![file])
        .prepare()
        .unwrap();
    let upload = &uploads[0];
    let store = BlobStore::open(paths.state.join("blobs")).unwrap();
    let start = ClientAction::StoreBlobPart {
        upload_id: CommandId::new(),
        image: true,
        total: input.len(),
        offset: 0,
        base64: base64::engine::general_purpose::STANDARD.encode(&input[..UPLOAD_PART_BYTES]),
    };
    assert!(matches!(
        sender.request(start).await.unwrap(),
        ServerResult::BlobProgress {
            received: UPLOAD_PART_BYTES
        }
    ));
    drop(sender);
    assert!(store.open_reader(&upload.reference).is_err());
    let mut sender = Client::connect(&paths).await.unwrap();
    let mut progress = vec![];
    sender.upload(upload, |n| progress.push(n)).await.unwrap();
    assert_eq!(progress.last(), Some(&input.len()));
    assert!(progress.len() >= 10 && progress.windows(2).all(|w| w[0] < w[1]));
    let mut saved = Vec::new();
    store
        .open_reader(&upload.reference)
        .unwrap()
        .read_to_end(&mut saved)
        .unwrap();
    assert_eq!(saved.len(), input.len());
    assert!(saved == input);
    drop(sender);
    quit.send(()).unwrap();
    service.await.unwrap().unwrap();
}
#[cfg(test)]
mod tests {
    use super::*;
    fn part(upload_id: CommandId, offset: usize, len: usize) -> ClientAction {
        ClientAction::StoreBlobPart {
            upload_id,
            image: true,
            total: UPLOAD_PART_BYTES + 3,
            offset,
            base64: base64::engine::general_purpose::STANDARD.encode(vec![7; len]),
        }
    }
    #[test]
    fn parts_are_sequential_and_belong_to_one_upload() {
        let mut staged = None;
        let id = CommandId::new();
        let start = part(id, 0, UPLOAD_PART_BYTES);
        let end = part(id, UPLOAD_PART_BYTES, 3);
        assert!(accept(&mut staged, &end).is_err());
        for wrong in [
            part(CommandId::new(), UPLOAD_PART_BYTES, 3),
            part(id, UPLOAD_PART_BYTES + 1, 2),
            part(id, UPLOAD_PART_BYTES, 2),
        ] {
            assert!(matches!(
                accept(&mut staged, &start),
                Ok(Received::More(UPLOAD_PART_BYTES))
            ));
            assert!(accept(&mut staged, &wrong).is_err());
            assert!(staged.is_none());
        }
        assert!(matches!(accept(&mut staged, &start), Ok(Received::More(_))));
        let Ok(Received::Complete(data)) = accept(&mut staged, &end) else {
            panic!()
        };
        assert_eq!(data, vec![7; UPLOAD_PART_BYTES + 3]);
        assert!(staged.is_none());
    }
}
