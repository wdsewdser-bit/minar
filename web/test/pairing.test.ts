import assert from "node:assert/strict";
import test from "node:test";
import { qrMatrix, qrSvg, type QrMatrix } from "../src/qr.ts";
import {
  PHONE_PAIR_SCOPES,
  absolutePairUrl,
  describeScopes,
  formatCountdown,
  formatPairCode,
  isLanEntry,
  isRevoked,
  normalizePairCode,
  pairRemainingMs,
  parsePairFragment,
} from "../src/pairingCore.ts";

// ---------- 配对纯函数 / pairing helpers ----------

test("short codes normalize like the Rust side and render as XXXX-XXXX", () => {
  assert.equal(normalizePairCode("abcd-efgh"), "ABCDEFGH");
  assert.equal(normalizePairCode(" ABCD EFGH "), "ABCDEFGH");
  assert.equal(formatPairCode("abcdefgh"), "ABCD-EFGH");
  assert.equal(normalizePairCode("ABCD-EFG"), null);
  assert.equal(normalizePairCode("ABCD-EFG\u0131"), null); // Unicode dotless i must not turn into 1
  assert.equal(normalizePairCode("ABCD-EFGU"), null); // U 不在字母表里 / U is not in the alphabet
  assert.equal(normalizePairCode("ioao-blco"), "10A0B1C0"); // O→0, I/L→1 like the Rust side
  assert.equal(normalizePairCode(""), null);
  assert.equal(formatPairCode("master-key-raw"), "master-key-raw");
});

test("pair fragments are parsed from scan links and cleared formats", () => {
  assert.equal(parsePairFragment("#p=ABCDEFGH"), "ABCDEFGH");
  assert.equal(parsePairFragment("#pair=abcd-efgh"), "ABCDEFGH");
  assert.equal(parsePairFragment("#code=ABCDEFGH&x=1"), "ABCDEFGH");
  assert.equal(parsePairFragment("http://192.168.1.6:8787/#p=ABCDEFGH"), "ABCDEFGH");
  assert.equal(parsePairFragment("#other=1"), null);
  assert.equal(parsePairFragment(""), null);
});

test("pair URLs become absolute for phones", () => {
  assert.equal(
    absolutePairUrl("/#p=ABCDEFGH", "http://192.168.1.6:8787"),
    "http://192.168.1.6:8787/#p=ABCDEFGH",
  );
  assert.equal(
    absolutePairUrl("http://192.168.1.6:8787/#p=ABCDEFGH", "http://127.0.0.1:8787"),
    "http://192.168.1.6:8787/#p=ABCDEFGH",
  );
  assert.equal(absolutePairUrl("", "http://127.0.0.1:8787/"), "http://127.0.0.1:8787/");
});

test("countdown and entry helpers", () => {
  assert.equal(pairRemainingMs(10_000, 4_000), 6_000);
  assert.equal(pairRemainingMs(1_000, 9_000), 0);
  assert.equal(pairRemainingMs(null, 9_000), 0);
  assert.equal(formatCountdown(90_000), "01:30");
  assert.equal(formatCountdown(-5), "00:00");
  assert.equal(isLanEntry("192.168.1.6"), true);
  assert.equal(isLanEntry("localhost"), false);
  assert.equal(isLanEntry("127.0.0.1"), false);
  assert.equal(describeScopes([...PHONE_PAIR_SCOPES]), "读·发·批·执行");
  assert.equal(isRevoked({ id: "d", label: "l", scopes: [], created_at_ms: 0, revoked_at_ms: 5 }), true);
  assert.equal(isRevoked({ id: "d", label: "l", scopes: [], created_at_ms: 0, revoked_at_ms: null }), false);
});

// ---------- 二维码结构 / QR structure ----------

const VERSION_ALIGN: Record<number, number[]> = {
  1: [],
  2: [6, 18],
  3: [6, 22],
  4: [6, 26],
  5: [6, 30],
};

function versionOf(matrix: QrMatrix): number {
  return (matrix.size - 17) / 4;
}

function isDark(matrix: QrMatrix, x: number, y: number): boolean {
  return matrix.modules[y][x];
}

function assertFinder(matrix: QrMatrix, x0: number, y0: number): void {
  for (let dy = 0; dy < 7; dy++) {
    for (let dx = 0; dx < 7; dx++) {
      const expected = Math.max(Math.abs(dx - 3), Math.abs(dy - 3)) !== 2;
      assert.equal(isDark(matrix, x0 + dx, y0 + dy), expected, `finder ${x0},${y0} ${dx},${dy}`);
    }
  }
}

function formatBitsFor(mask: number): number[] {
  const data = (0 << 3) | mask; // ECC M = 0
  let rem = data;
  for (let i = 0; i < 10; i++) rem = (rem << 1) ^ ((rem >>> 9) * 0x537);
  const bits = ((data << 10) | rem) ^ 0x5412;
  return Array.from({ length: 15 }, (_, i) => (bits >>> i) & 1);
}

function readFormatCopy(matrix: QrMatrix): number[] {
  const size = matrix.size;
  const bits: number[] = [];
  for (let i = 0; i <= 5; i++) bits.push(isDark(matrix, 8, i) ? 1 : 0);
  bits.push(isDark(matrix, 8, 7) ? 1 : 0);
  bits.push(isDark(matrix, 8, 8) ? 1 : 0);
  bits.push(isDark(matrix, 7, 8) ? 1 : 0);
  for (let i = 9; i < 15; i++) bits.push(isDark(matrix, 14 - i, 8) ? 1 : 0);
  const second: number[] = [];
  for (let i = 0; i < 8; i++) second.push(isDark(matrix, size - 1 - i, 8) ? 1 : 0);
  for (let i = 8; i < 15; i++) second.push(isDark(matrix, 8, size - 15 + i) ? 1 : 0);
  assert.deepEqual(bits, second, "both format copies must agree");
  return bits;
}

function detectMask(matrix: QrMatrix): number {
  const bits = readFormatCopy(matrix);
  for (let mask = 0; mask < 8; mask++) {
    if (JSON.stringify(bits) === JSON.stringify(formatBitsFor(mask))) return mask;
  }
  throw new Error(`no valid format information: ${bits.join("")}`);
}

function functionMap(version: number, size: number): boolean[][] {
  const map = Array.from({ length: size }, () => new Array<boolean>(size).fill(false));
  const mark = (x: number, y: number) => {
    if (x >= 0 && y >= 0 && x < size && y < size) map[y][x] = true;
  };
  for (const [cx, cy] of [
    [3, 3],
    [size - 4, 3],
    [3, size - 4],
  ]) {
    for (let dy = -4; dy <= 4; dy++) for (let dx = -4; dx <= 4; dx++) mark(cx + dx, cy + dy);
  }
  for (let i = 0; i < size; i++) {
    mark(6, i);
    mark(i, 6);
  }
  const align = VERSION_ALIGN[version];
  for (let i = 0; i < align.length; i++) {
    for (let j = 0; j < align.length; j++) {
      const corner =
        (i === 0 && j === 0) ||
        (i === 0 && j === align.length - 1) ||
        (i === align.length - 1 && j === 0);
      if (corner) continue;
      for (let dy = -2; dy <= 2; dy++) for (let dx = -2; dx <= 2; dx++) mark(align[i] + dx, align[j] + dy);
    }
  }
  for (let i = 0; i <= 5; i++) mark(8, i);
  mark(8, 7);
  mark(8, 8);
  mark(7, 8);
  for (let i = 9; i < 15; i++) mark(14 - i, 8);
  for (let i = 0; i < 8; i++) mark(size - 1 - i, 8);
  for (let i = 8; i < 15; i++) mark(8, size - 15 + i);
  mark(8, size - 8);
  return map;
}

const MASK_FNS = [
  (x: number, y: number) => (x + y) % 2 === 0,
  (_x: number, y: number) => y % 2 === 0,
  (x: number) => x % 3 === 0,
  (x: number, y: number) => (x + y) % 3 === 0,
  (x: number, y: number) => (Math.floor(x / 3) + Math.floor(y / 2)) % 2 === 0,
  (x: number, y: number) => ((x * y) % 2) + ((x * y) % 3) === 0,
  (x: number, y: number) => (((x * y) % 2) + ((x * y) % 3)) % 2 === 0,
  (x: number, y: number) => (((x + y) % 2) + ((x * y) % 3)) % 2 === 0,
];

/** 独立解码器：验证置位顺序、掩码与数据往返 / Independent decoder: placement, mask and payload round trip. */
function decode(matrix: QrMatrix): string {
  const version = versionOf(matrix);
  const size = matrix.size;
  const mask = detectMask(matrix);
  const fn = functionMap(version, size);
  const bytes: number[] = [];
  let current = 0;
  let count = 0;
  const push = (bit: number) => {
    current = (current << 1) | bit;
    count++;
    if (count === 8) {
      bytes.push(current);
      current = 0;
      count = 0;
    }
  };
  let visited = 0;
  for (let right = size - 1; right >= 1; right -= 2) {
    if (right === 6) right = 5;
    for (let vert = 0; vert < size; vert++) {
      for (let j = 0; j < 2; j++) {
        const x = right - j;
        const upward = ((right + 1) & 2) === 0;
        const y = upward ? size - 1 - vert : vert;
        if (fn[y][x]) continue;
        const bit = isDark(matrix, x, y) !== MASK_FNS[mask](x, y);
        push(bit ? 1 : 0);
        visited++;
      }
    }
  }
  assert.equal(visited % 8, version === 1 ? 0 : 7, "remainder bits per version");
  // 首个码字：模式 + 长度 / first codewords: mode nibble then length
  const allBits: number[] = [];
  for (const byte of bytes) for (let i = 7; i >= 0; i--) allBits.push((byte >>> i) & 1);
  const mode = parseInt(allBits.slice(0, 4).join(""), 2);
  assert.equal(mode, 4, "byte mode");
  const length = parseInt(allBits.slice(4, 12).join(""), 2);
  const out: number[] = [];
  for (let i = 0; i < length; i++) {
    out.push(parseInt(allBits.slice(12 + i * 8, 20 + i * 8).join(""), 2));
  }
  return new TextDecoder().decode(new Uint8Array(out));
}

test("QR symbols carry standard finder, timing, alignment and format modules", () => {
  const payload = "http://192.168.1.6:8787/#p=ABCDEFGH";
  const matrix = qrMatrix(payload);
  const size = matrix.size;
  assert.ok([21, 25, 29, 33, 37].includes(size), `unexpected size ${size}`);
  assert.equal(versionOf(matrix), 3, `payload fits version 3, got ${versionOf(matrix)}`);
  assertFinder(matrix, 0, 0);
  assertFinder(matrix, size - 7, 0);
  assertFinder(matrix, 0, size - 7);
  // 分隔带必须全浅 / separators are light
  for (let i = 0; i < 8; i++) {
    assert.equal(isDark(matrix, 7, i), false);
    assert.equal(isDark(matrix, i, 7), false);
    assert.equal(isDark(matrix, size - 8, i), false);
    assert.equal(isDark(matrix, size - 1 - i, 7), false);
    assert.equal(isDark(matrix, 7, size - 1 - i), false);
    assert.equal(isDark(matrix, i, size - 8), false);
  }
  // 时序图样 / timing patterns
  for (let i = 8; i < size - 8; i++) {
    assert.equal(isDark(matrix, i, 6), i % 2 === 0, `timing col ${i}`);
    assert.equal(isDark(matrix, 6, i), i % 2 === 0, `timing row ${i}`);
  }
  // 对齐图样（版本 3 只有一个 22,22）/ single alignment pattern for version 3
  for (let dy = -2; dy <= 2; dy++) {
    for (let dx = -2; dx <= 2; dx++) {
      const expected = Math.max(Math.abs(dx), Math.abs(dy)) !== 1;
      assert.equal(isDark(matrix, 22 + dx, 22 + dy), expected, `alignment ${dx},${dy}`);
    }
  }
  assert.equal(isDark(matrix, 8, size - 8), true, "dark module");
  detectMask(matrix); // 两份格式信息一致且 BCH 合法 / both copies agree and pass BCH
});

test("QR payloads round-trip through an independent decoder", () => {
  const payloads = [
    "A",
    "http://127.0.0.1:8787/#p=ABCDEFGH",
    "http://192.168.1.6:8787/#p=ABCDEFGH",
    "http://192.168.100.200:65535/#p=ZZZZZZZZ",
  ];
  for (const payload of payloads) {
    const matrix = qrMatrix(payload);
    assert.equal(decode(matrix), payload, `round trip ${payload}`);
    assert.deepEqual(qrMatrix(payload).modules, matrix.modules, "deterministic output");
  }
});

test("long payloads escalate versions and oversize input fails closed", () => {
  const longest = "http://192.168.100.200:65535/#p=ABCDEFGH";
  assert.equal(versionOf(qrMatrix(longest)), 3);
  // 版本 3 的字节上限是 42，版本 4 是 62 / version 3 holds 42 bytes, version 4 holds 62.
  assert.ok(longest.length <= 42);
  const padded = longest + "x".repeat(62 - longest.length);
  assert.equal(padded.length, 62);
  assert.equal(versionOf(qrMatrix(padded)), 4);
  assert.equal(versionOf(qrMatrix(padded + "x")), 5);
  assert.throws(() => qrMatrix("x".repeat(200)), /too long/);
  assert.throws(() => qrMatrix(""), /must not be empty/);
});

test("SVG output is self-contained, light-backed and quiet-zoned", () => {
  const svg = qrSvg("http://192.168.1.6:8787/#p=ABCDEFGH", { scale: 4, margin: 4 });
  assert.match(svg, /^<svg xmlns="http:\/\/www\.w3\.org\/2000\/svg"/);
  const dim = qrMatrix("http://192.168.1.6:8787/#p=ABCDEFGH").size + 8;
  assert.ok(svg.includes(`viewBox="0 0 ${dim} ${dim}"`));
  assert.ok(svg.includes('fill="#ffffff"'), "light background for scanners");
  assert.ok(svg.includes("<path d=\"M"), "dark modules as one path");
  assert.ok(!svg.includes("<script"), "no script inside the QR markup");
  assert.ok(svg.includes('role="img"'));
});
