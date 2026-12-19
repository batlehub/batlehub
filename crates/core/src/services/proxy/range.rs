//! RFC 0058 §5.3 L3: `Range` on an artifact read, for the `huggingface` kind
//! only (§14 q4). The range rides a task-local scoped around
//! [`ProxyService::handle`] rather than a field of [`ProxyRequest`], so every
//! check of `handle` stays on the path and the other kinds' requests, built
//! in some forty places, are untouched. Whatever path serves the bytes takes
//! the range when it answers it; one that serves the file whole (firewall-only,
//! `no-store`, `verify_on_serve`) leaves it, and the caller answers `200`.

use std::cell::Cell;

use futures::StreamExt;

use crate::error::CoreError;
use crate::ports::ByteStream;

use super::{ProxyRequest, ProxyResponse, ProxyService};

/// `bytes=start-` (`end: None`) or `bytes=start-end`, inclusive, already
/// resolved against the file's size by the caller (`start < size`,
/// `start <= end < size`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: Option<u64>,
}

tokio::task_local! {
    static ASKED: Cell<Option<ByteRange>>;
}

/// The range this request asked for and nothing has answered yet.
pub(super) fn asked() -> Option<ByteRange> {
    ASKED.try_with(Cell::get).ok().flatten()
}

/// Say the range was answered: the stream handed back is exactly its bytes.
pub(super) fn answered() {
    let _ = ASKED.try_with(|c| c.set(None));
}

/// `stream`, ended after `range.end` when the range is closed. `stream`
/// starts at `range.start`.
pub(super) fn bounded(stream: ByteStream, range: ByteRange) -> ByteStream {
    let Some(end) = range.end else {
        return stream;
    };
    let len = end.saturating_sub(range.start).saturating_add(1);
    Box::pin(stream.scan(len, |left, chunk| {
        let out = match chunk {
            _ if *left == 0 => None,
            Ok(mut b) => {
                if b.len() as u64 > *left {
                    // Below `b.len()`, so the cast cannot truncate.
                    b.truncate(*left as usize);
                }
                *left -= b.len() as u64;
                Some(Ok(b))
            }
            Err(e) => Some(Err::<_, CoreError>(e)),
        };
        futures::future::ready(out)
    }))
}

impl ProxyService {
    /// [`Self::handle`] for `Range: bytes=…`: the same checks, and `true` with
    /// the response when its stream is exactly `range`'s bytes; `false` when
    /// the path that served it answers the whole file (a `200`).
    pub async fn handle_range(
        &self,
        req: ProxyRequest,
        range: ByteRange,
    ) -> Result<(ProxyResponse, bool), CoreError> {
        ASKED
            .scope(Cell::new(Some(range)), async {
                let response = self.handle(req).await?;
                Ok((response, asked().is_none()))
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[tokio::test]
    async fn a_closed_range_ends_the_stream_at_its_last_byte() {
        let chunks: Vec<Result<Bytes, CoreError>> = ["ab", "cde", "fg"]
            .iter()
            .map(|c| Ok(Bytes::from_static(c.as_bytes())))
            .collect();
        let s: ByteStream = Box::pin(futures::stream::iter(chunks));
        let r = ByteRange {
            start: 0,
            end: Some(3),
        };
        let out = crate::ports::collect_byte_stream(bounded(s, r))
            .await
            .unwrap();
        assert_eq!(&out[..], b"abcd");
    }
}
