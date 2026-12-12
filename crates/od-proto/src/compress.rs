//! Pluggable streaming zlib encoder boundary.

/// Result of one streaming encode call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodeProgress {
    /// Number of bytes from this call's input accepted by the encoder.
    pub consumed: usize,
    /// Number of bytes written to this call's output buffer.
    pub written: usize,
    /// Why the encoder stopped.
    pub status: EncodeStatus,
}

/// State of a streaming zlib encoder after a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeStatus {
    /// The whole supplied input slice was consumed; the caller may reuse its
    /// scratch buffer and supply the next source block.
    NeedInput,
    /// Supply more output space and retry with the unconsumed input suffix.
    NeedOutput,
    /// The final zlib trailer has been written. The stream is complete.
    Finished,
}

/// A caller-owned implementation of the OpenDisplay zlib stream encoder.
///
/// Implementations may wrap a third-party encoder. They must emit a complete RFC
/// 1950 stream with CM=8, CINFO=1, no preset dictionary, an RFC 1951 DEFLATE
/// payload whose backward distances are at most 512 bytes, and a valid big-endian
/// Adler-32 trailer. They must not retain references to either slice after return.
/// The protocol permits receivers with `CINFO <= 1`; this API chooses the exact
/// 512-byte window (`CINFO = 1`) for every encoder backend.
///
/// The caller owns the encoder and chooses both input and output block sizes. An
/// implementation may allocate internally; this trait keeps that choice outside
/// `od-proto` and does not promise a particular memory footprint. `NeedInput` must
/// mean the whole supplied input slice was consumed; return `NeedOutput` if any
/// input remains or output space is required. On a call with `finish = true`, the
/// status must be `NeedOutput`, `Finished`, or an error. This lets callers reuse a
/// fixed input scratch buffer once the encoder asks for more input.
pub trait ZlibEncoder {
    /// Backend-specific failure.
    type Error;

    /// Consume some input and write a prefix of the encoded stream.
    ///
    /// Set `finish` when `input` contains the final bytes of the stream. If output
    /// fills before finishing, call again with the unconsumed input suffix, a new
    /// output buffer, and `finish` still set. Once `Finished` is returned, the
    /// instance cannot encode another stream unless its implementation documents
    /// and provides an explicit reset operation. On `Err`, discard the state and
    /// stream output unless the specific error is documented as recoverable with
    /// no state or output mutation; progress is reported only for successful calls.
    fn encode(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        finish: bool,
    ) -> Result<EncodeProgress, Self::Error>;
}

/// One-shot status from decoding a raw RFC 1951 stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawDeflateStatus {
    NeedInput,
    NeedOutput,
    Finished,
}

/// Progress made while decoding one complete raw-DEFLATE stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawDeflateProgress {
    pub consumed: usize,
    pub written: usize,
    pub status: RawDeflateStatus,
}

/// Pluggable raw-DEFLATE decoder for bounded protocol data such as compressed
/// `DisplayMode` sequences. Implementations must use a history window no larger
/// than 1024 bytes, write only to the caller's output, and report `Finished`
/// only after the final block. `consumed` must exclude any trailing input.
pub trait RawDeflateDecoder {
    type Error;

    fn decode_raw(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<RawDeflateProgress, Self::Error>;
}
