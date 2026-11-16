/**
 * 最小二维码编码器：字节模式、ECC M、版本 1–5、只产出 SVG。
 * Minimal QR encoder: byte mode, ECC level M, versions 1–5, SVG output only.
 *
 * 不引入第三方依赖；手机扫码内容就是配对链接（一次性短码）。
 * No third-party dependency; the scanned payload is the one-shot pairing link.
 */

export interface QrMatrix {
  version: number;
  size: number;
  /** modules[row][col]，true 表示深色 / true means dark */
  modules: boolean[][];
}

interface VersionSpec {
  version: number;
  total: number;
  data: number;
  ecc: number;
  blocks: number;
  align: number[];
  remainder: number;
}

/** 版本 1–5 的 ECC M 参数（总码字 / 数据码字 / 每块 ECC / 块数 / 对齐图样中心 / 补齐位）。
 *  ECC-M parameters for versions 1–5 (total codewords / data codewords / ecc per block / blocks / alignment centers / remainder bits). */
const SPECS: VersionSpec[] = [
  { version: 1, total: 26, data: 16, ecc: 10, blocks: 1, align: [], remainder: 0 },
  { version: 2, total: 44, data: 28, ecc: 16, blocks: 1, align: [6, 18], remainder: 7 },
  { version: 3, total: 70, data: 44, ecc: 26, blocks: 1, align: [6, 22], remainder: 7 },
  { version: 4, total: 100, data: 64, ecc: 18, blocks: 2, align: [6, 26], remainder: 7 },
  { version: 5, total: 134, data: 86, ecc: 24, blocks: 2, align: [6, 30], remainder: 7 },
];

/** 格式信息里的 ECC 等级位：M = 0 / ECC level bits in the format information: M = 0. */
const ECC_M_BITS = 0;

function gfMul(x: number, y: number): number {
  let z = 0;
  for (let i = 7; i >= 0; i--) {
    z = ((z << 1) ^ ((z >>> 7) & 1 ? 0x11d : 0)) & 0xff;
    z ^= (y >>> i) & 1 ? x : 0;
  }
  return z;
}

function rsDivisor(degree: number): number[] {
  const result = new Array<number>(degree).fill(0);
  result[degree - 1] = 1;
  let root = 1;
  for (let i = 0; i < degree; i++) {
    for (let j = 0; j < degree; j++) {
      result[j] = gfMul(result[j], root);
      if (j + 1 < degree) result[j] ^= result[j + 1];
    }
    root = gfMul(root, 0x02);
  }
  return result;
}

function rsRemainder(data: number[], divisor: number[]): number[] {
  const result = new Array<number>(divisor.length).fill(0);
  for (const byte of data) {
    const factor = byte ^ result[0];
    result.shift();
    result.push(0);
    for (let i = 0; i < divisor.length; i++) {
      result[i] ^= gfMul(divisor[i], factor);
    }
  }
  return result;
}

function pickSpec(byteLength: number): VersionSpec {
  const neededBits = 4 + 8 + byteLength * 8;
  for (const spec of SPECS) {
    if (neededBits <= spec.data * 8) return spec;
  }
  throw new Error(
    `QR payload too long: ${byteLength} bytes (max ${SPECS[SPECS.length - 1].data} codewords at ECC M)`,
  );
}

function encodeData(bytes: number[], spec: VersionSpec): number[] {
  const bits: number[] = [];
  const push = (value: number, width: number) => {
    for (let i = width - 1; i >= 0; i--) bits.push((value >>> i) & 1);
  };
  push(0b0100, 4); // 字节模式 / byte mode
  push(bytes.length, 8); // 版本 1–9 的字符计数为 8 位 / 8-bit count for versions 1–9
  for (const byte of bytes) push(byte, 8);
  const capacity = spec.data * 8;
  for (let i = 0; i < 4 && bits.length < capacity; i++) bits.push(0);
  while (bits.length % 8 !== 0) bits.push(0);
  const data: number[] = [];
  for (let i = 0; i < bits.length; i += 8) {
    let byte = 0;
    for (let j = 0; j < 8; j++) byte = (byte << 1) | bits[i + j];
    data.push(byte);
  }
  let pad = 0xec;
  while (data.length < spec.data) {
    data.push(pad);
    pad = pad === 0xec ? 0x11 : 0xec;
  }
  return data;
}

function interleave(data: number[], spec: VersionSpec): number[] {
  const divisor = rsDivisor(spec.ecc);
  const blockLen = spec.data / spec.blocks;
  const blocks: number[][] = [];
  for (let i = 0; i < spec.blocks; i++) {
    blocks.push(data.slice(i * blockLen, (i + 1) * blockLen));
  }
  const eccBlocks = blocks.map((block) => rsRemainder(block, divisor));
  const out: number[] = [];
  for (let i = 0; i < blockLen; i++) {
    for (const block of blocks) out.push(block[i]);
  }
  for (let i = 0; i < spec.ecc; i++) {
    for (const ecc of eccBlocks) out.push(ecc[i]);
  }
  return out;
}

const MASKS: Array<(x: number, y: number) => boolean> = [
  (x, y) => (x + y) % 2 === 0,
  (_x, y) => y % 2 === 0,
  (x) => x % 3 === 0,
  (x, y) => (x + y) % 3 === 0,
  (x, y) => (Math.floor(x / 3) + Math.floor(y / 2)) % 2 === 0,
  (x, y) => ((x * y) % 2) + ((x * y) % 3) === 0,
  (x, y) => (((x * y) % 2) + ((x * y) % 3)) % 2 === 0,
  (x, y) => (((x + y) % 2) + ((x * y) % 3)) % 2 === 0,
];

class Builder {
  readonly size: number;
  readonly modules: boolean[][];
  readonly isFunction: boolean[][];

  constructor(version: number) {
    this.size = 17 + version * 4;
    this.modules = Array.from({ length: this.size }, () =>
      new Array<boolean>(this.size).fill(false),
    );
    this.isFunction = Array.from({ length: this.size }, () =>
      new Array<boolean>(this.size).fill(false),
    );
  }

  setFunction(x: number, y: number, dark: boolean): void {
    this.modules[y][x] = dark;
    this.isFunction[y][x] = true;
  }

  drawFinder(cx: number, cy: number): void {
    for (let dy = -4; dy <= 4; dy++) {
      for (let dx = -4; dx <= 4; dx++) {
        const x = cx + dx;
        const y = cy + dy;
        if (x < 0 || y < 0 || x >= this.size || y >= this.size) continue;
        const distance = Math.max(Math.abs(dx), Math.abs(dy));
        this.setFunction(x, y, distance !== 2 && distance !== 4);
      }
    }
  }

  drawAlignment(cx: number, cy: number): void {
    for (let dy = -2; dy <= 2; dy++) {
      for (let dx = -2; dx <= 2; dx++) {
        this.setFunction(cx + dx, cy + dy, Math.max(Math.abs(dx), Math.abs(dy)) !== 1);
      }
    }
  }

  drawFormatBits(mask: number): void {
    let data = (ECC_M_BITS << 3) | mask;
    let rem = data;
    for (let i = 0; i < 10; i++) {
      rem = (rem << 1) ^ ((rem >>> 9) * 0x537);
    }
    const bits = ((data << 10) | rem) ^ 0x5412;
    const bit = (index: number) => ((bits >>> index) & 1) !== 0;

    for (let i = 0; i <= 5; i++) this.setFunction(8, i, bit(i));
    this.setFunction(8, 7, bit(6));
    this.setFunction(8, 8, bit(7));
    this.setFunction(7, 8, bit(8));
    for (let i = 9; i < 15; i++) this.setFunction(14 - i, 8, bit(i));

    for (let i = 0; i < 8; i++) this.setFunction(this.size - 1 - i, 8, bit(i));
    for (let i = 8; i < 15; i++) this.setFunction(8, this.size - 15 + i, bit(i));
    this.setFunction(8, this.size - 8, true); // 固定深色模块 / fixed dark module
  }

  applyMask(mask: number): void {
    const fn = MASKS[mask];
    for (let y = 0; y < this.size; y++) {
      for (let x = 0; x < this.size; x++) {
        if (!this.isFunction[y][x] && fn(x, y)) {
          this.modules[y][x] = !this.modules[y][x];
        }
      }
    }
  }

  clone(): boolean[][] {
    return this.modules.map((row) => [...row]);
  }
}

function placeCodewords(builder: Builder, codewords: number[], remainder: number): void {
  const { size, modules, isFunction } = builder;
  let index = 0;
  const totalBits = codewords.length * 8 + remainder;
  const bitAt = (i: number) =>
    i < codewords.length * 8 ? ((codewords[i >>> 3] >>> (7 - (i & 7))) & 1) !== 0 : false;
  for (let right = size - 1; right >= 1; right -= 2) {
    if (right === 6) right = 5;
    for (let vert = 0; vert < size; vert++) {
      for (let j = 0; j < 2; j++) {
        const x = right - j;
        const upward = ((right + 1) & 2) === 0;
        const y = upward ? size - 1 - vert : vert;
        if (!isFunction[y][x] && index < totalBits) {
          modules[y][x] = bitAt(index);
          index++;
        }
      }
    }
  }
}

function penaltyScore(modules: boolean[][], size: number): number {
  let score = 0;
  // 规则 1：同色连续 5 个以上 / rule 1: runs of five or more
  for (let y = 0; y < size; y++) {
    let run = 1;
    for (let x = 1; x < size; x++) {
      if (modules[y][x] === modules[y][x - 1]) {
        run++;
      } else {
        if (run >= 5) score += 3 + (run - 5);
        run = 1;
      }
    }
    if (run >= 5) score += 3 + (run - 5);
  }
  for (let x = 0; x < size; x++) {
    let run = 1;
    for (let y = 1; y < size; y++) {
      if (modules[y][x] === modules[y - 1][x]) {
        run++;
      } else {
        if (run >= 5) score += 3 + (run - 5);
        run = 1;
      }
    }
    if (run >= 5) score += 3 + (run - 5);
  }
  // 规则 2：2x2 同色块 / rule 2: 2x2 blocks
  for (let y = 0; y < size - 1; y++) {
    for (let x = 0; x < size - 1; x++) {
      const color = modules[y][x];
      if (
        modules[y][x + 1] === color &&
        modules[y + 1][x] === color &&
        modules[y + 1][x + 1] === color
      ) {
        score += 3;
      }
    }
  }
  // 规则 3：类定位图样 1:1:3:1:1 / rule 3: finder-like patterns
  const patterns = [
    [true, false, true, true, true, false, true, false, false, false, false],
    [false, false, false, false, true, false, true, true, true, false, true],
  ];
  const matches = (line: boolean[], start: number, pattern: boolean[]) =>
    pattern.every((value, offset) => line[start + offset] === value);
  for (let y = 0; y < size; y++) {
    for (let x = 0; x + 11 <= size; x++) {
      const line = modules[y];
      for (const pattern of patterns) if (matches(line, x, pattern)) score += 40;
    }
  }
  for (let x = 0; x < size; x++) {
    const line = modules.map((row) => row[x]);
    for (let y = 0; y + 11 <= size; y++) {
      for (const pattern of patterns) if (matches(line, y, pattern)) score += 40;
    }
  }
  // 规则 4：深色比例偏离 50% / rule 4: dark module balance
  let dark = 0;
  for (const row of modules) for (const cell of row) if (cell) dark++;
  const percent = (dark * 100) / (size * size);
  score += Math.floor(Math.abs(percent - 50) / 5) * 10;
  return score;
}

export function qrMatrix(text: string): QrMatrix {
  if (!text) throw new Error("QR payload must not be empty");
  const bytes = Array.from(new TextEncoder().encode(text));
  const spec = pickSpec(bytes.length);
  const builder = new Builder(spec.version);
  const size = builder.size;

  // 时序图样先画，定位图样后画并覆盖其上（定位图样的第 6 行/列是深色）
  // Timing first; finders are drawn afterwards and overwrite the modules they own.
  for (let i = 0; i < size; i++) {
    builder.setFunction(6, i, i % 2 === 0);
    builder.setFunction(i, 6, i % 2 === 0);
  }
  builder.drawFinder(3, 3);
  builder.drawFinder(size - 4, 3);
  builder.drawFinder(3, size - 4);
  const align = spec.align;
  for (let i = 0; i < align.length; i++) {
    for (let j = 0; j < align.length; j++) {
      const corner =
        (i === 0 && j === 0) ||
        (i === 0 && j === align.length - 1) ||
        (i === align.length - 1 && j === 0);
      if (!corner) builder.drawAlignment(align[i], align[j]);
    }
  }
  builder.drawFormatBits(0); // 占位并标记功能区 / reserve format modules

  const codewords = interleave(encodeData(bytes, spec), spec);
  placeCodewords(builder, codewords, spec.remainder);

  let bestMask = 0;
  let bestScore = Number.POSITIVE_INFINITY;
  for (let mask = 0; mask < 8; mask++) {
    builder.applyMask(mask);
    builder.drawFormatBits(mask);
    const score = penaltyScore(builder.modules, size);
    if (score < bestScore) {
      bestScore = score;
      bestMask = mask;
    }
    builder.applyMask(mask);
  }
  builder.applyMask(bestMask);
  builder.drawFormatBits(bestMask);

  return { version: spec.version, size, modules: builder.clone() };
}

export interface QrSvgOptions {
  scale?: number;
  margin?: number;
  dark?: string;
  light?: string;
  label?: string;
}

function escapeXml(value: string): string {
  return value
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

/** 生成自包含 SVG；深色模块走白底，扫码器在暗色主题下也能读。
 *  Self-contained SVG on a light background so scanners work in dark themes. */
export function qrSvg(text: string, options: QrSvgOptions = {}): string {
  const scale = options.scale ?? 6;
  const margin = options.margin ?? 4;
  const dark = options.dark ?? "#0f1117";
  const light = options.light ?? "#ffffff";
  const matrix = qrMatrix(text);
  const dim = matrix.size + margin * 2;
  let path = "";
  for (let y = 0; y < matrix.size; y++) {
    for (let x = 0; x < matrix.size; x++) {
      if (matrix.modules[y][x]) path += `M${x + margin} ${y + margin}h1v1h-1z`;
    }
  }
  const label = escapeXml(options.label ?? "配对二维码 / pairing QR code");
  return [
    `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${dim} ${dim}" width="${dim * scale}" height="${dim * scale}" shape-rendering="crispEdges" role="img" aria-label="${label}">`,
    `<rect width="${dim}" height="${dim}" fill="${light}"/>`,
    `<path d="${path}" fill="${dark}"/>`,
    "</svg>",
  ].join("");
}
