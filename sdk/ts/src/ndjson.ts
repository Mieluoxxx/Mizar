import type { Readable } from "node:stream";

/**
 * Split a byte stream strictly on LF (0x0a), stripping an optional trailing CR (0x0d).
 * Avoids node:readline, which splits on U+2028/U+2029 inside valid JSON strings.
 */
export function attachNdjsonReader(
  stream: Readable,
  onLine: (line: string) => void,
): () => void {
  let buffered: Buffer = Buffer.alloc(0);

  const emitSlice = (slice: Buffer): void => {
    const end =
      slice.length > 0 && slice[slice.length - 1] === 0x0d
        ? slice.length - 1
        : slice.length;
    onLine(slice.subarray(0, end).toString("utf8"));
  };

  const onData = (chunk: Buffer | string): void => {
    const buf = typeof chunk === "string" ? Buffer.from(chunk, "utf8") : chunk;
    buffered = buffered.length === 0 ? buf : Buffer.concat([buffered, buf]);

    let offset = 0;
    while (true) {
      const nl = buffered.indexOf(0x0a, offset);
      if (nl === -1) {
        break;
      }
      emitSlice(buffered.subarray(offset, nl));
      offset = nl + 1;
    }

    if (offset > 0) {
      buffered =
        offset >= buffered.length ? Buffer.alloc(0) : buffered.subarray(offset);
    }
  };

  const onEnd = (): void => {
    if (buffered.length > 0) {
      emitSlice(buffered);
      buffered = Buffer.alloc(0);
    }
  };

  stream.on("data", onData);
  stream.on("end", onEnd);

  return () => {
    stream.off("data", onData);
    stream.off("end", onEnd);
  };
}
