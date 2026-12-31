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
// Budget of the page task that is in progress. `await` does not use
// Promise.prototype.then, so a continuation cannot carry a budget by itself.
// The task therefore keeps its budget until its promise settles. The next
// task waits in the queue. It cannot reset or spend the running budget, and
// it starts from zero when it runs. Sync work inside the running task shares
// that budget (a content read inside an operator list is still one task).
let activeDecodedStreamBudget = null;
let decodedStreamTurn = 0;
const decodedStreamBudgetQueue = [];
function pumpDecodedStreamBudget() {
  const next = decodedStreamBudgetQueue.shift();
  if (next) next();
}
function withDecodedStreamBudget(fn) {
  if (decodedStreamTurn > 0) return fn();
  if (activeDecodedStreamBudget) {
    return new Promise((resolve, reject) => {
      decodedStreamBudgetQueue.push(() => {
        try {
          resolve(withDecodedStreamBudget(fn));
        } catch (error) {
          reject(error);
        }
      });
    });
  }
  const budget = new DecodedStreamBudget();
  const previous = activeDecodedStreamBudget;
  activeDecodedStreamBudget = budget;
  decodedStreamTurn++;
  let result;
  try {
    result = fn();
  } catch (error) {
    decodedStreamTurn--;
    activeDecodedStreamBudget = previous;
    pumpDecodedStreamBudget();
    throw error;
  }
  if (result && typeof result.then === "function") {
    // The task has suspended. Leave the budget in place for its continuations.
    // decodedStreamTurn is 0, so a different task queues instead of sharing.
    decodedStreamTurn--;
    return result.then(
      (value) => {
        if (activeDecodedStreamBudget === budget) activeDecodedStreamBudget = previous;
        pumpDecodedStreamBudget();
        return value;
      },
      (error) => {
        if (activeDecodedStreamBudget === budget) activeDecodedStreamBudget = previous;
        pumpDecodedStreamBudget();
        throw error;
      },
    );
  }
  decodedStreamTurn--;
  activeDecodedStreamBudget = previous;
  pumpDecodedStreamBudget();
  return result;
}
