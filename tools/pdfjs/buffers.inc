// A filter can outlive the task that constructed it. Capture that budget
  // when the filter receives its dictionary, before it allocates any output.
  #dict;
  get dict() { return this.#dict; }
  set dict(value) {
    this.#dict = value;
    this._decodedStreamBudget ??= value?.xref?.activeDecodedStreamBudget;
  }
  get decodedStreamBudget() {
    const xref = this.dict?.xref;
    if (xref?.activeDecodedStreamBudget) return this._decodedStreamBudget = xref.activeDecodedStreamBudget;
    return this._decodedStreamBudget ??= xref?.decodedStreamBudget ?? new DecodedStreamBudget();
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
