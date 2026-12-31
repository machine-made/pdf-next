get decodedStreamBudget() {
    // A running task always wins, and the stream remembers it. Construction
    // stores the same budget, so a later getBytes still counts after the task
    // promise settles. The next task charges its own budget. Outside a task
    // the stream keeps one budget (the document fallback, or a private one)
    // and a caught failure stays failed.
    if (activeDecodedStreamBudget) return this._decodedStreamBudget = activeDecodedStreamBudget;
    return this._decodedStreamBudget ??=
      this.dict?.xref?.decodedStreamBudget ?? new DecodedStreamBudget();
  }
  reserveDecodedBytes(length, allocation = length) {
    const budget = this.decodedStreamBudget;
    if (!Number.isSafeInteger(length) || length < 0 || length > MAX_DECODED_STREAM_BYTES) {
      budget.fail();
    }
    budget.reserve(allocation);
  }
  ensureBuffer(length) {
    const buffer = this.buffer;
    this.reserveDecodedBytes(length, 0);
    if (length <= buffer.byteLength) return buffer;
    let capacity = this.minBufferLength;
    while (capacity < length) capacity *= 2;
    this.reserveDecodedBytes(capacity);
    const grown = new Uint8Array(capacity);
    grown.set(buffer);
    return this.buffer = grown;
  }
  async asyncGetBytesFromDecompressionStream() {
    // The native API can allocate an entire chunk's expanded output before JS
    // sees it (https://compression.spec.whatwg.org/#decompress-and-enqueue-a-chunk).
    // Use the existing software fallback so all growth is checked beforehand.
    this.stream.reset();
    return { decompressed: null, compressed: this.stream.getBytes() };
  }
