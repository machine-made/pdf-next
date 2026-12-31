// pdf-next local patch: bound generic stream decoding, including every filter
// layer. MAX_DOCUMENT_DECODE_BYTES is the per-page-task cap (one operator
// list, one text read, one annotation read), not a document lifetime total.
// The name stays so tools/check_pdf_stream_limits.mjs can replace this line.
// The cap counts cumulative allocations (also old buffers during growth and
// Brotli output chunks plus their joined copy), never GC estimates. A failed
// task does not stick: the next task builds a new budget. The 64 MiB cap is
// still per stream.
const MAX_DECODED_STREAM_BYTES = 64 * 1024 * 1024;
const MAX_DOCUMENT_DECODE_BYTES = 256 * 1024 * 1024;
class DecodedStreamLimitError extends FormatError {
  constructor() {
    super("PDF decoded stream byte limit exceeded");
  }
}
class DecodedStreamBudget {
  allocated = 0;
  failed = false;
  reserve(bytes) {
    if (this.failed || !Number.isSafeInteger(bytes) || bytes < 0 ||
        bytes > MAX_DOCUMENT_DECODE_BYTES - this.allocated) {
      this.fail();
    }
    this.allocated += bytes;
  }
  fail() {
    this.failed = true;
    throw new DecodedStreamLimitError();
  }
}
// Each PDF has its own XRef, even in a shared worker. Serialize page tasks
// only within that document. The next task waits on a completion signal,
// never on a previous result or error. Nested reads call the private Page
// methods directly and share the running task's budget across awaits.
async function withDecodedStreamBudget(xref, run) {
  const previous = xref.decodedStreamTurn;
  const { promise, resolve } = Promise.withResolvers();
  xref.decodedStreamTurn = promise;
  if (previous) await previous;
  xref.activeDecodedStreamBudget = new DecodedStreamBudget();
  try {
    return await run();
  } finally {
    xref.activeDecodedStreamBudget = null;
    if (xref.decodedStreamTurn === promise) xref.decodedStreamTurn = null;
    resolve();
  }
}
