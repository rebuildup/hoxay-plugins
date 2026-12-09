import { readFileSync } from "node:fs";

const PNG_SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) {
      c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    }
    table[n] = c >>> 0;
  }
  return table;
})();

function crc32(buf: Buffer): number {
  let crc = 0xffffffff;
  for (const byte of buf) {
    crc = (CRC_TABLE[(crc ^ byte) & 0xff] ?? 0) ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

/**
 * Read PNG dimensions only after validating the chunk stream: every
 * chunk must be fully present, carry a matching CRC, and the file must
 * end at IEND. A truncated or corrupt capture returns null so callers
 * fail verification instead of trusting a surviving IHDR header.
 */
export function pngSize(file: string): { width: number; height: number } | null {
  const buf = readFileSync(file);
  if (buf.length < PNG_SIGNATURE.length + 25) return null;
  if (!buf.subarray(0, PNG_SIGNATURE.length).equals(PNG_SIGNATURE)) return null;

  let offset = PNG_SIGNATURE.length;
  let width: number | null = null;
  let height: number | null = null;
  let sawIhdr = false;
  let sawIdat = false;

  while (offset < buf.length) {
    if (buf.length - offset < 8) return null;
    const length = buf.readUInt32BE(offset);
    const type = buf.toString("ascii", offset + 4, offset + 8);
    if (!/^[A-Za-z]{4}$/.test(type)) return null;
    const dataStart = offset + 8;
    const dataEnd = dataStart + length;
    const crcEnd = dataEnd + 4;
    if (dataEnd > buf.length || crcEnd > buf.length) return null;
    const storedCrc = buf.readUInt32BE(dataEnd);
    if (crc32(buf.subarray(offset + 4, dataEnd)) !== storedCrc) return null;

    if (!sawIhdr) {
      if (type !== "IHDR" || length !== 13) return null;
      width = buf.readUInt32BE(dataStart);
      height = buf.readUInt32BE(dataStart + 4);
      sawIhdr = true;
    } else if (type === "IHDR") {
      return null;
    }
    if (type === "IDAT") sawIdat = true;
    if (type === "IEND") {
      if (length !== 0 || crcEnd !== buf.length || !sawIdat || width === null || height === null) {
        return null;
      }
      return { width, height };
    }
    offset = crcEnd;
  }
  return null;
}
