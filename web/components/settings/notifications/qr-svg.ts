/**
 * Pure TypeScript ISO/IEC 18004 QR Code SVG encoder (versions 1-10, Byte mode, ECC M/L).
 * Zero external dependencies and zero network requests.
 */

type EcLevel = "M" | "L";

interface BlockSpec {
  ecPerBlock: number;
  g1Count: number;
  g1Data: number;
  g2Count: number;
  g2Data: number;
}

const ECC_M_BLOCKS: readonly BlockSpec[] = [
  { ecPerBlock: 10, g1Count: 1, g1Data: 16, g2Count: 0, g2Data: 0 }, // v1
  { ecPerBlock: 16, g1Count: 1, g1Data: 28, g2Count: 0, g2Data: 0 }, // v2
  { ecPerBlock: 26, g1Count: 1, g1Data: 44, g2Count: 0, g2Data: 0 }, // v3
  { ecPerBlock: 18, g1Count: 2, g1Data: 32, g2Count: 0, g2Data: 0 }, // v4
  { ecPerBlock: 24, g1Count: 2, g1Data: 43, g2Count: 0, g2Data: 0 }, // v5
  { ecPerBlock: 16, g1Count: 4, g1Data: 27, g2Count: 0, g2Data: 0 }, // v6
  { ecPerBlock: 18, g1Count: 4, g1Data: 31, g2Count: 0, g2Data: 0 }, // v7
  { ecPerBlock: 22, g1Count: 2, g1Data: 38, g2Count: 2, g2Data: 39 }, // v8
  { ecPerBlock: 22, g1Count: 3, g1Data: 36, g2Count: 2, g2Data: 37 }, // v9
  { ecPerBlock: 26, g1Count: 4, g1Data: 43, g2Count: 1, g2Data: 44 }, // v10
];

const ECC_L_BLOCKS: readonly BlockSpec[] = [
  { ecPerBlock: 7, g1Count: 1, g1Data: 19, g2Count: 0, g2Data: 0 }, // v1
  { ecPerBlock: 10, g1Count: 1, g1Data: 34, g2Count: 0, g2Data: 0 }, // v2
  { ecPerBlock: 15, g1Count: 1, g1Data: 55, g2Count: 0, g2Data: 0 }, // v3
  { ecPerBlock: 20, g1Count: 1, g1Data: 80, g2Count: 0, g2Data: 0 }, // v4
  { ecPerBlock: 26, g1Count: 1, g1Data: 108, g2Count: 0, g2Data: 0 }, // v5
  { ecPerBlock: 18, g1Count: 2, g1Data: 68, g2Count: 0, g2Data: 0 }, // v6
  { ecPerBlock: 20, g1Count: 2, g1Data: 78, g2Count: 0, g2Data: 0 }, // v7
  { ecPerBlock: 24, g1Count: 2, g1Data: 97, g2Count: 0, g2Data: 0 }, // v8
  { ecPerBlock: 30, g1Count: 2, g1Data: 116, g2Count: 0, g2Data: 0 }, // v9
  { ecPerBlock: 18, g1Count: 2, g1Data: 68, g2Count: 2, g2Data: 69 }, // v10
];

const ALIGNMENT_CENTERS: readonly (readonly number[])[] = [
  [],
  [6, 18],
  [6, 22],
  [6, 26],
  [6, 30],
  [6, 34],
  [6, 22, 38],
  [6, 24, 42],
  [6, 26, 46],
  [6, 28, 50],
];

const GF_EXP = new Uint8Array(512);
const GF_LOG = new Uint8Array(256);
(() => {
  let x = 1;
  for (let i = 0; i < 255; i += 1) {
    GF_EXP[i] = x;
    GF_LOG[x] = i;
    x <<= 1;
    if (x & 0x100) x ^= 0x11d;
  }
  for (let i = 255; i < 512; i += 1) GF_EXP[i] = GF_EXP[i - 255];
})();

function gfMul(a: number, b: number): number {
  if (a === 0 || b === 0) return 0;
  return GF_EXP[GF_LOG[a] + GF_LOG[b]];
}

function rsGenerator(degree: number): Uint8Array {
  let poly = new Uint8Array([1]);
  for (let i = 0; i < degree; i += 1) {
    const next = new Uint8Array(poly.length + 1);
    const factor = GF_EXP[i];
    for (let j = 0; j < poly.length; j += 1) {
      next[j] ^= poly[j];
      next[j + 1] ^= gfMul(poly[j], factor);
    }
    poly = next;
  }
  return poly;
}

function rsComputeEcc(data: Uint8Array, ecLen: number): Uint8Array {
  const gen = rsGenerator(ecLen);
  const rem = new Uint8Array(ecLen);
  for (const byte of data) {
    const factor = byte ^ rem[0];
    rem.copyWithin(0, 1);
    rem[ecLen - 1] = 0;
    for (let i = 0; i < ecLen; i += 1) {
      rem[i] ^= gfMul(gen[i + 1], factor);
    }
  }
  return rem;
}

function totalDataBytes(spec: BlockSpec): number {
  return spec.g1Count * spec.g1Data + spec.g2Count * spec.g2Data;
}

function selectVersion(byteLen: number): { version: number; ecLevel: EcLevel; spec: BlockSpec } {
  for (const ecLevel of ["M", "L"] as const) {
    const table = ecLevel === "M" ? ECC_M_BLOCKS : ECC_L_BLOCKS;
    for (let idx = 0; idx < table.length; idx += 1) {
      const version = idx + 1;
      const spec = table[idx];
      const headerBits = 4 + (version <= 9 ? 8 : 16);
      const maxBytes = Math.floor((totalDataBytes(spec) * 8 - headerBits) / 8);
      if (byteLen <= maxBytes) {
        return { version, ecLevel, spec };
      }
    }
  }
  throw new Error(`QR payload exceeds version 10 capacity (${byteLen} bytes)`);
}

function encodeDataCodewords(bytes: Uint8Array, version: number, spec: BlockSpec): Uint8Array {
  const capacityBytes = totalDataBytes(spec);
  const bits: number[] = [];
  const pushBits = (value: number, len: number) => {
    for (let i = len - 1; i >= 0; i -= 1) bits.push((value >>> i) & 1);
  };

  pushBits(0b0100, 4); // Byte mode
  pushBits(bytes.length, version <= 9 ? 8 : 16);
  for (const b of bytes) pushBits(b, 8);

  const capacityBits = capacityBytes * 8;
  const termLen = Math.min(4, capacityBits - bits.length);
  pushBits(0, termLen);
  while (bits.length % 8 !== 0) bits.push(0);

  const out = new Uint8Array(capacityBytes);
  const dataByteLen = bits.length / 8;
  for (let i = 0; i < dataByteLen; i += 1) {
    let val = 0;
    for (let j = 0; j < 8; j += 1) val = (val << 1) | bits[i * 8 + j];
    out[i] = val;
  }
  let padToggle = 0;
  for (let i = dataByteLen; i < capacityBytes; i += 1) {
    out[i] = padToggle === 0 ? 0xec : 0x11;
    padToggle ^= 1;
  }
  return out;
}

function interleaveBlocks(data: Uint8Array, spec: BlockSpec): Uint8Array {
  const dataBlocks: Uint8Array[] = [];
  const ecBlocks: Uint8Array[] = [];
  let offset = 0;

  for (let i = 0; i < spec.g1Count; i += 1) {
    const slice = data.subarray(offset, offset + spec.g1Data);
    offset += spec.g1Data;
    dataBlocks.push(slice);
    ecBlocks.push(rsComputeEcc(slice, spec.ecPerBlock));
  }
  for (let i = 0; i < spec.g2Count; i += 1) {
    const slice = data.subarray(offset, offset + spec.g2Data);
    offset += spec.g2Data;
    dataBlocks.push(slice);
    ecBlocks.push(rsComputeEcc(slice, spec.ecPerBlock));
  }

  const maxDataLen = Math.max(spec.g1Data, spec.g2Data);
  const out: number[] = [];
  for (let i = 0; i < maxDataLen; i += 1) {
    for (const block of dataBlocks) {
      if (i < block.length) out.push(block[i]);
    }
  }
  for (let i = 0; i < spec.ecPerBlock; i += 1) {
    for (const block of ecBlocks) out.push(block[i]);
  }
  return new Uint8Array(out);
}

function formatInfoBits(ecLevel: EcLevel, mask: number): number {
  const ecBits = ecLevel === "L" ? 0b01 : 0b00;
  const data = (ecBits << 3) | mask;
  let rem = data << 10;
  for (let i = 14; i >= 10; i -= 1) {
    if ((rem >>> i) & 1) rem ^= 0x537 << (i - 10);
  }
  return ((data << 10) | rem) ^ 0x5412;
}

function versionInfoBits(version: number): number {
  let rem = version << 12;
  for (let i = 17; i >= 12; i -= 1) {
    if ((rem >>> i) & 1) rem ^= 0x1f25 << (i - 12);
  }
  return (version << 12) | rem;
}

function maskPredicate(mask: number, r: number, c: number): boolean {
  switch (mask) {
    case 0:
      return (r + c) % 2 === 0;
    case 1:
      return r % 2 === 0;
    case 2:
      return c % 3 === 0;
    case 3:
      return (r + c) % 3 === 0;
    case 4:
      return (Math.floor(r / 2) + Math.floor(c / 3)) % 2 === 0;
    case 5:
      return ((r * c) % 2) + ((r * c) % 3) === 0;
    case 6:
      return (((r * c) % 2) + ((r * c) % 3)) % 2 === 0;
    default:
      return (((r + c) % 2) + ((r * c) % 3)) % 2 === 0;
  }
}

function buildBaseMatrix(version: number): {
  size: number;
  modules: Uint8Array;
  isFunction: Uint8Array;
} {
  const size = version * 4 + 17;
  const modules = new Uint8Array(size * size);
  const isFunction = new Uint8Array(size * size);
  const setFn = (r: number, c: number, dark: boolean) => {
    if (r < 0 || c < 0 || r >= size || c >= size) return;
    modules[r * size + c] = dark ? 1 : 0;
    isFunction[r * size + c] = 1;
  };

  // Finder patterns + separators
  const drawFinder = (top: number, left: number) => {
    for (let dr = -1; dr <= 7; dr += 1) {
      for (let dc = -1; dc <= 7; dc += 1) {
        const inside = dr >= 0 && dr <= 6 && dc >= 0 && dc <= 6;
        const border = dr === 0 || dr === 6 || dc === 0 || dc === 6;
        const core = dr >= 2 && dr <= 4 && dc >= 2 && dc <= 4;
        setFn(top + dr, left + dc, inside && (border || core));
      }
    }
  };
  drawFinder(0, 0);
  drawFinder(0, size - 7);
  drawFinder(size - 7, 0);

  // Timing patterns
  for (let i = 8; i < size - 8; i += 1) {
    const dark = i % 2 === 0;
    setFn(6, i, dark);
    setFn(i, 6, dark);
  }

  // Alignment patterns
  const centers = ALIGNMENT_CENTERS[version - 1];
  for (const cr of centers) {
    for (const cc of centers) {
      const overlapsFinder =
        (cr <= 8 && cc <= 8) || (cr <= 8 && cc >= size - 9) || (cr >= size - 9 && cc <= 8);
      if (overlapsFinder) continue;
      for (let dr = -2; dr <= 2; dr += 1) {
        for (let dc = -2; dc <= 2; dc += 1) {
          const dark = Math.max(Math.abs(dr), Math.abs(dc)) !== 1;
          setFn(cr + dr, cc + dc, dark);
        }
      }
    }
  }

  // Reserve format info areas & dark module
  for (let i = 0; i <= 8; i += 1) {
    if (i !== 6) {
      setFn(8, i, false);
      setFn(i, 8, false);
    }
  }
  for (let i = 0; i < 8; i += 1) setFn(8, size - 1 - i, false);
  for (let i = 0; i < 7; i += 1) setFn(size - 1 - i, 8, false);
  setFn(4 * version + 9, 8, true);

  // Version info (v7+)
  if (version >= 7) {
    const bits = versionInfoBits(version);
    for (let i = 0; i < 18; i += 1) {
      const dark = ((bits >>> i) & 1) === 1;
      const a = Math.floor(i / 3);
      const b = i % 3;
      setFn(size - 11 + b, a, dark);
      setFn(a, size - 11 + b, dark);
    }
  }

  return { size, modules, isFunction };
}

function drawFormatInfo(
  modules: Uint8Array,
  size: number,
  ecLevel: EcLevel,
  mask: number,
): void {
  const bits = formatInfoBits(ecLevel, mask);
  const bitAt = (i: number) => ((bits >>> i) & 1) === 1;
  const set = (r: number, c: number, dark: boolean) => {
    modules[r * size + c] = dark ? 1 : 0;
  };
  for (let i = 0; i <= 5; i += 1) set(i, 8, bitAt(i));
  set(7, 8, bitAt(6));
  set(8, 8, bitAt(7));
  set(8, 7, bitAt(8));
  for (let i = 9; i < 15; i += 1) set(8, 14 - i, bitAt(i));
  for (let i = 0; i < 8; i += 1) set(8, size - 1 - i, bitAt(i));
  for (let i = 8; i < 15; i += 1) set(size - 15 + i, 8, bitAt(i));
}

function placeCodewords(
  modules: Uint8Array,
  isFunction: Uint8Array,
  size: number,
  codewords: Uint8Array,
): void {
  let bitIdx = 0;
  const totalBits = codewords.length * 8;
  let upward = true;
  for (let right = size - 1; right >= 1; right -= 2) {
    if (right === 6) right = 5;
    for (let step = 0; step < size; step += 1) {
      const r = upward ? size - 1 - step : step;
      for (let j = 0; j < 2; j += 1) {
        const c = right - j;
        const pos = r * size + c;
        if (isFunction[pos]) continue;
        let dark = false;
        if (bitIdx < totalBits) {
          dark = ((codewords[bitIdx >>> 3] >>> (7 - (bitIdx & 7))) & 1) === 1;
          bitIdx += 1;
        }
        modules[pos] = dark ? 1 : 0;
      }
    }
    upward = !upward;
  }
}

function penaltyScore(modules: Uint8Array, size: number): number {
  let score = 0;
  const at = (r: number, c: number) => modules[r * size + c];

  // Rule 1: consecutive runs
  for (let r = 0; r < size; r += 1) {
    let run = 1;
    for (let c = 1; c < size; c += 1) {
      if (at(r, c) === at(r, c - 1)) run += 1;
      else {
        if (run >= 5) score += 3 + (run - 5);
        run = 1;
      }
    }
    if (run >= 5) score += 3 + (run - 5);
  }
  for (let c = 0; c < size; c += 1) {
    let run = 1;
    for (let r = 1; r < size; r += 1) {
      if (at(r, c) === at(r - 1, c)) run += 1;
      else {
        if (run >= 5) score += 3 + (run - 5);
        run = 1;
      }
    }
    if (run >= 5) score += 3 + (run - 5);
  }

  // Rule 2: 2x2 blocks
  for (let r = 0; r < size - 1; r += 1) {
    for (let c = 0; c < size - 1; c += 1) {
      const v = at(r, c);
      if (v === at(r, c + 1) && v === at(r + 1, c) && v === at(r + 1, c + 1)) score += 3;
    }
  }

  // Rule 4: dark ratio balance
  let dark = 0;
  for (const m of modules) dark += m;
  const pct = (dark * 100) / (size * size);
  score += Math.floor(Math.abs(pct - 50) / 5) * 10;
  return score;
}

export function encodeQrMatrix(text: string): { size: number; modules: Uint8Array } {
  const bytes = new TextEncoder().encode(text);
  const { version, ecLevel, spec } = selectVersion(bytes.length);
  const data = encodeDataCodewords(bytes, version, spec);
  const codewords = interleaveBlocks(data, spec);
  const base = buildBaseMatrix(version);
  placeCodewords(base.modules, base.isFunction, base.size, codewords);

  let bestMask = 0;
  let bestScore = Number.POSITIVE_INFINITY;
  let bestModules = new Uint8Array(base.modules.length);

  for (let mask = 0; mask < 8; mask += 1) {
    const candidate = new Uint8Array(base.modules);
    for (let r = 0; r < base.size; r += 1) {
      for (let c = 0; c < base.size; c += 1) {
        const pos = r * base.size + c;
        if (!base.isFunction[pos] && maskPredicate(mask, r, c)) {
          candidate[pos] ^= 1;
        }
      }
    }
    drawFormatInfo(candidate, base.size, ecLevel, mask);
    const score = penaltyScore(candidate, base.size);
    if (score < bestScore) {
      bestScore = score;
      bestMask = mask;
      bestModules = candidate;
    }
  }
  void bestMask;
  return { size: base.size, modules: bestModules };
}

export function renderQrSvg(text: string, quietZone = 4): string {
  const { size, modules } = encodeQrMatrix(text);
  const total = size + quietZone * 2;
  const parts: string[] = [];
  for (let r = 0; r < size; r += 1) {
    for (let c = 0; c < size; c += 1) {
      if (modules[r * size + c]) {
        parts.push(`M${c + quietZone},${r + quietZone}h1v1h-1z`);
      }
    }
  }
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${total} ${total}" shape-rendering="crispEdges" role="img" aria-label="微信扫码二维码"><rect width="${total}" height="${total}" fill="#ffffff"/><path d="${parts.join("")}" fill="#111111"/></svg>`;
}
