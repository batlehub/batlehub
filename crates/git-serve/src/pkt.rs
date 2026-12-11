//! pkt-line framing: a bounded reader over a request body, and the writers.

use gix_packetline::{decode, PacketLineRef};

use crate::Error;

/// The most payload one pkt-line carries: 65 520 bytes on the wire, less the
/// four-byte length header.
pub const MAX_DATA_LEN: usize = 65_516;

/// Side-band-64k payload: one byte of the line goes to the band number.
const MAX_BAND_LEN: usize = MAX_DATA_LEN - 1;

/// One decoded pkt-line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pkt<'a> {
    /// A data line, its trailing `\n` (if any) kept.
    Data(&'a [u8]),
    /// `0000`.
    Flush,
    /// `0001`.
    Delim,
    /// `0002`, which only a stateless transport writes and no request carries.
    ResponseEnd,
}

/// The pkt-lines of a request body, decoded one at a time so that a caller
/// counting lines stops reading at its bound instead of after the body.
#[derive(Debug, Clone)]
pub struct PktLines<'a> {
    rest: &'a [u8],
}

impl<'a> PktLines<'a> {
    /// Read `body` from its start.
    pub fn new(body: &'a [u8]) -> Self {
        Self { rest: body }
    }

    /// Whether every byte of the body has been read.
    pub fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }
}

impl<'a> Iterator for PktLines<'a> {
    type Item = Result<Pkt<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let step = match decode::streaming(self.rest) {
            // gix-packetline already refuses a length past 65 520.
            Ok(decode::Stream::Complete {
                line,
                bytes_consumed,
            }) => self.rest.get(bytes_consumed..).map(|rest| {
                let pkt = match line {
                    PacketLineRef::Data(d) => Pkt::Data(d),
                    PacketLineRef::Flush => Pkt::Flush,
                    PacketLineRef::Delimiter => Pkt::Delim,
                    PacketLineRef::ResponseEnd => Pkt::ResponseEnd,
                };
                (pkt, rest)
            }),
            Ok(decode::Stream::Incomplete { .. }) => None,
            Err(_) => {
                self.rest = &[];
                return Some(Err(Error::PktLine));
            }
        };
        match step {
            Some((pkt, rest)) => {
                self.rest = rest;
                Some(Ok(pkt))
            }
            None => {
                self.rest = &[];
                Some(Err(Error::Truncated))
            }
        }
    }
}

/// Append `payload` as one data pkt-line. The caller guarantees
/// `payload.len() <= MAX_DATA_LEN`.
pub(crate) fn write(out: &mut Vec<u8>, payload: &[u8]) {
    let len = payload.len().saturating_add(4);
    out.extend_from_slice(format!("{len:04x}").as_bytes());
    out.extend_from_slice(payload);
}

/// Append `payload` as one data pkt-line, refusing one that does not fit.
pub(crate) fn data(out: &mut Vec<u8>, payload: &[u8]) -> Result<(), Error> {
    if payload.len() > MAX_DATA_LEN {
        return Err(Error::LineTooLong);
    }
    write(out, payload);
    Ok(())
}

/// Append `bytes` as side-band-64k band 1 (pack data) pkt-lines.
pub(crate) fn band1(out: &mut Vec<u8>, bytes: &[u8]) {
    for chunk in bytes.chunks(MAX_BAND_LEN) {
        let len = chunk.len().saturating_add(5);
        out.extend_from_slice(format!("{len:04x}").as_bytes());
        out.push(1);
        out.extend_from_slice(chunk);
    }
}

pub(crate) const FLUSH: &[u8] = b"0000";
pub(crate) const DELIM: &[u8] = b"0001";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_data_flush_and_delim() {
        let lines: Vec<_> = PktLines::new(b"0009hello00010000").collect();
        assert_eq!(
            lines.into_iter().collect::<Result<Vec<_>, _>>().ok(),
            Some(vec![Pkt::Data(b"hello"), Pkt::Delim, Pkt::Flush])
        );
    }

    #[test]
    fn a_truncated_line_is_refused() {
        let mut lines = PktLines::new(b"000ahello");
        assert!(matches!(lines.next(), Some(Err(Error::Truncated))));
        assert!(lines.next().is_none());
    }

    #[test]
    fn a_bad_header_is_refused() {
        assert!(matches!(
            PktLines::new(b"zzzz").next(),
            Some(Err(Error::PktLine))
        ));
        assert!(matches!(
            PktLines::new(b"0003").next(),
            Some(Err(Error::PktLine))
        ));
    }

    #[test]
    fn a_line_at_the_limit_is_read_and_one_past_it_refused() {
        let mut at = b"fff0".to_vec();
        at.resize(65_520, b'a');
        assert!(
            matches!(PktLines::new(&at).next(), Some(Ok(Pkt::Data(d))) if d.len() == MAX_DATA_LEN)
        );

        let mut past = b"fff1".to_vec();
        past.resize(65_521, b'a');
        assert!(matches!(
            PktLines::new(&past).next(),
            Some(Err(Error::PktLine))
        ));
    }

    #[test]
    fn writers_frame_and_bound() {
        let mut out = Vec::new();
        assert!(data(&mut out, b"ls-refs\n").is_ok());
        assert_eq!(out, b"000cls-refs\n");
        assert!(matches!(
            data(&mut Vec::new(), &vec![0; MAX_DATA_LEN + 1]),
            Err(Error::LineTooLong)
        ));

        let mut band = Vec::new();
        band1(&mut band, &vec![7; MAX_BAND_LEN + 1]);
        let lines: Vec<_> = PktLines::new(&band)
            .collect::<Result<_, _>>()
            .unwrap_or_default();
        assert_eq!(lines.len(), 2);
        assert!(matches!(lines[0], Pkt::Data(d) if d.len() == MAX_DATA_LEN && d[0] == 1));
        assert!(matches!(lines[1], Pkt::Data(&[1, 7])));
    }
}
