// Pure client-side ISO/IEC 18004 QR Code encoder (Byte mode, Versions 1..15, EC Levels L/M/Q/H).
// Zero external dependencies and zero server requests: renders `otpauth://` URIs
// directly as SVG path geometry for TOTP 2FA enrollment.

export type QrEcLevel = 'L' | 'M' | 'Q' | 'H';

export interface QrMatrix {
	/** QR version (1..15). */
	version: number;
	/** Error correction level ('L' | 'M' | 'Q' | 'H'). */
	ecLevel: QrEcLevel;
	/** Matrix width/height in modules (21..77). */
	size: number;
	/** Quiet zone width in modules (ISO standard: 4). */
	quietZone: number;
	/** Boolean grid (`modules[y][x] === true` means dark module). */
	modules: boolean[][];
	/** SVG `viewBox` string covering matrix + quiet zone on all sides. */
	viewBox: string;
	/** Compact SVG `<path d="...">` string drawing all dark modules. */
	path: string;
}

/** ISO/IEC 18004 Table 12 — 2-bit format info error correction level indicators. */
const EC_FORMAT_BITS: Record<QrEcLevel, number> = {
	L: 0b01,
	M: 0b00,
	Q: 0b11,
	H: 0b10
};

/**
 * Version parameters per Error Correction Level (ISO/IEC 18004 Table 9, Versions 1..15).
 * Tuple: [totalCodewords, ecCodewordsPerBlock, group1Blocks, group1Data, group2Blocks, group2Data].
 */
type VersionRow = readonly [number, number, number, number, number, number];

const VERSION_TABLES: Record<QrEcLevel, readonly VersionRow[]> = {
	L: [
		[26, 7, 1, 19, 0, 0], // v1 (17 bytes)
		[44, 10, 1, 34, 0, 0], // v2 (32 bytes)
		[70, 15, 1, 55, 0, 0], // v3 (53 bytes)
		[100, 20, 1, 80, 0, 0], // v4 (78 bytes)
		[134, 26, 1, 108, 0, 0], // v5 (106 bytes)
		[172, 18, 2, 68, 0, 0], // v6 (134 bytes)
		[196, 20, 2, 78, 0, 0], // v7 (154 bytes)
		[242, 24, 2, 97, 0, 0], // v8 (192 bytes)
		[292, 30, 2, 116, 0, 0], // v9 (230 bytes)
		[346, 18, 2, 68, 2, 69], // v10 (271 bytes)
		[404, 20, 4, 81, 0, 0], // v11 (321 bytes)
		[466, 24, 2, 92, 2, 93], // v12 (367 bytes)
		[532, 26, 4, 107, 0, 0], // v13 (425 bytes)
		[581, 30, 3, 115, 1, 116], // v14 (458 bytes)
		[655, 22, 5, 87, 1, 88] // v15 (520 bytes)
	],
	M: [
		[26, 10, 1, 16, 0, 0], // v1 (14 bytes)
		[44, 16, 1, 28, 0, 0], // v2 (26 bytes)
		[70, 26, 1, 44, 0, 0], // v3 (42 bytes)
		[100, 18, 2, 32, 0, 0], // v4 (62 bytes)
		[134, 24, 2, 43, 0, 0], // v5 (84 bytes)
		[172, 16, 4, 27, 0, 0], // v6 (106 bytes)
		[196, 18, 4, 31, 0, 0], // v7 (122 bytes)
		[242, 22, 2, 38, 2, 39], // v8 (152 bytes)
		[292, 22, 3, 36, 2, 37], // v9 (180 bytes)
		[346, 26, 4, 43, 1, 44], // v10 (213 bytes)
		[404, 30, 1, 50, 4, 51], // v11 (251 bytes)
		[466, 22, 6, 36, 2, 37], // v12 (287 bytes)
		[532, 22, 8, 37, 1, 38], // v13 (331 bytes)
		[581, 24, 4, 40, 5, 41], // v14 (362 bytes)
		[655, 24, 5, 41, 5, 42] // v15 (412 bytes)
	],
	Q: [
		[26, 13, 1, 13, 0, 0], // v1 (11 bytes)
		[44, 22, 1, 22, 0, 0], // v2 (20 bytes)
		[70, 18, 2, 17, 0, 0], // v3 (32 bytes)
		[100, 26, 2, 24, 0, 0], // v4 (46 bytes)
		[134, 18, 2, 15, 2, 16], // v5 (60 bytes)
		[172, 24, 4, 19, 0, 0], // v6 (74 bytes)
		[196, 18, 2, 14, 4, 15], // v7 (86 bytes)
		[242, 22, 4, 18, 2, 19], // v8 (108 bytes)
		[292, 20, 4, 16, 4, 17], // v9 (130 bytes)
		[346, 24, 6, 19, 2, 20], // v10 (151 bytes)
		[404, 28, 4, 22, 4, 23], // v11 (177 bytes)
		[466, 26, 4, 20, 6, 21], // v12 (203 bytes)
		[532, 24, 8, 20, 4, 21], // v13 (241 bytes)
		[581, 20, 11, 16, 5, 17], // v14 (258 bytes)
		[655, 30, 5, 24, 7, 25] // v15 (292 bytes)
	],
	H: [
		[26, 17, 1, 9, 0, 0], // v1 (7 bytes)
		[44, 28, 1, 16, 0, 0], // v2 (14 bytes)
		[70, 22, 2, 13, 0, 0], // v3 (24 bytes)
		[100, 16, 4, 9, 0, 0], // v4 (34 bytes)
		[134, 22, 2, 11, 2, 12], // v5 (44 bytes)
		[172, 28, 4, 15, 0, 0], // v6 (58 bytes)
		[196, 26, 4, 13, 1, 14], // v7 (64 bytes)
		[242, 26, 4, 14, 2, 15], // v8 (84 bytes)
		[292, 24, 4, 12, 4, 13], // v9 (98 bytes)
		[346, 28, 6, 15, 2, 16], // v10 (119 bytes)
		[404, 24, 3, 12, 8, 13], // v11 (137 bytes)
		[466, 28, 7, 14, 4, 15], // v12 (155 bytes)
		[532, 22, 12, 11, 4, 12], // v13 (177 bytes)
		[581, 24, 11, 12, 5, 13], // v14 (194 bytes)
		[655, 24, 11, 12, 7, 13] // v15 (220 bytes)
	]
};

/** Alignment pattern center coordinates per version (ISO/IEC 18004 Annex E). */
const ALIGNMENT_POSITIONS: readonly (readonly number[])[] = [
	[], // v1
	[6, 18], // v2
	[6, 22], // v3
	[6, 26], // v4
	[6, 30], // v5
	[6, 34], // v6
	[6, 22, 38], // v7
	[6, 24, 42], // v8
	[6, 26, 46], // v9
	[6, 28, 50], // v10
	[6, 30, 54], // v11
	[6, 32, 58], // v12
	[6, 34, 62], // v13
	[6, 26, 46, 66], // v14
	[6, 26, 48, 70] // v15
];

// GF(256) with primitive polynomial x^8 + x^4 + x^3 + x^2 + 1 (0x11d).
const GF_EXP = new Uint8Array(512);
const GF_LOG = new Uint8Array(256);
{
	let x = 1;
	for (let i = 0; i < 255; i++) {
		GF_EXP[i] = x;
		GF_LOG[x] = i;
		x <<= 1;
		if (x & 0x100) x ^= 0x11d;
	}
	for (let i = 255; i < 512; i++) GF_EXP[i] = GF_EXP[i - 255]!;
}

function gfMul(a: number, b: number): number {
	if (a === 0 || b === 0) return 0;
	return GF_EXP[GF_LOG[a]! + GF_LOG[b]!]!;
}

function rsGenerator(degree: number): Uint8Array {
	let poly = new Uint8Array([1]);
	for (let i = 0; i < degree; i++) {
		const next = new Uint8Array(poly.length + 1);
		const factor = GF_EXP[i]!;
		for (let j = 0; j < poly.length; j++) {
			next[j] = next[j]! ^ poly[j]!;
			next[j + 1] = next[j + 1]! ^ gfMul(poly[j]!, factor);
		}
		poly = next;
	}
	return poly;
}

function rsRemainder(data: Uint8Array, ecCount: number): Uint8Array {
	const gen = rsGenerator(ecCount);
	const rem = new Uint8Array(ecCount);
	for (let i = 0; i < data.length; i++) {
		const factor = data[i]! ^ rem[0]!;
		rem.copyWithin(0, 1);
		rem[ecCount - 1] = 0;
		for (let j = 0; j < ecCount; j++) {
			rem[j] = rem[j]! ^ gfMul(gen[j + 1]!, factor);
		}
	}
	return rem;
}

function pickVersion(byteLen: number, ecLevel: QrEcLevel): number {
	const table = VERSION_TABLES[ecLevel];
	for (let v = 1; v <= table.length; v++) {
		const [, , g1b, g1d, g2b, g2d] = table[v - 1]!;
		const dataCodewords = g1b * g1d + g2b * g2d;
		const countBits = v <= 9 ? 8 : 16;
		const capacityBytes = Math.floor((dataCodewords * 8 - 4 - countBits) / 8);
		if (byteLen <= capacityBytes) return v;
	}
	throw new Error('Text too long for QR code');
}

function buildCodewords(bytes: Uint8Array, version: number, ecLevel: QrEcLevel): Uint8Array {
	const [totalCodewords, ecPerBlock, g1Blocks, g1Data, g2Blocks, g2Data] =
		VERSION_TABLES[ecLevel][version - 1]!;
	const dataCapacity = g1Blocks * g1Data + g2Blocks * g2Data;
	const bits: number[] = [];
	const pushBits = (val: number, len: number) => {
		for (let i = len - 1; i >= 0; i--) bits.push((val >>> i) & 1);
	};

	// Byte mode indicator (0100) + character count
	pushBits(0b0100, 4);
	pushBits(bytes.length, version <= 9 ? 8 : 16);
	for (const b of bytes) pushBits(b, 8);

	// Terminator (up to 4 zero bits)
	const maxBits = dataCapacity * 8;
	const term = Math.min(4, maxBits - bits.length);
	for (let i = 0; i < term; i++) bits.push(0);
	while (bits.length % 8 !== 0) bits.push(0);

	const data = new Uint8Array(dataCapacity);
	let byteIdx = 0;
	for (let i = 0; i < bits.length; i += 8) {
		let val = 0;
		for (let j = 0; j < 8; j++) val = (val << 1) | bits[i + j]!;
		data[byteIdx++] = val;
	}
	// Pad alternating 0xEC, 0x11
	let padToggle = true;
	while (byteIdx < dataCapacity) {
		data[byteIdx++] = padToggle ? 0xec : 0x11;
		padToggle = !padToggle;
	}

	// Split into RS blocks and interleave
	const blocks: Uint8Array[] = [];
	const ecBlocks: Uint8Array[] = [];
	let offset = 0;
	for (let i = 0; i < g1Blocks; i++) {
		const slice = data.subarray(offset, offset + g1Data);
		blocks.push(slice);
		ecBlocks.push(rsRemainder(slice, ecPerBlock));
		offset += g1Data;
	}
	for (let i = 0; i < g2Blocks; i++) {
		const slice = data.subarray(offset, offset + g2Data);
		blocks.push(slice);
		ecBlocks.push(rsRemainder(slice, ecPerBlock));
		offset += g2Data;
	}

	const out = new Uint8Array(totalCodewords);
	let outIdx = 0;
	const maxBlockLen = Math.max(g1Data, g2Data);
	for (let i = 0; i < maxBlockLen; i++) {
		for (const blk of blocks) {
			if (i < blk.length) out[outIdx++] = blk[i]!;
		}
	}
	for (let i = 0; i < ecPerBlock; i++) {
		for (const ec of ecBlocks) out[outIdx++] = ec[i]!;
	}
	return out;
}

function bchFormatBits(ecBits: number, mask: number): number {
	const data = (ecBits << 3) | mask;
	let rem = data;
	for (let i = 0; i < 10; i++) rem = (rem << 1) ^ ((rem >>> 9) * 0x537);
	return ((data << 10) | rem) ^ 0x5412;
}

function bchVersionBits(version: number): number {
	let rem = version;
	for (let i = 0; i < 12; i++) rem = (rem << 1) ^ ((rem >>> 11) * 0x1f25);
	return (version << 12) | rem;
}

function createGrid(size: number): boolean[][] {
	return Array.from({ length: size }, () => Array<boolean>(size).fill(false));
}

function drawFinder(modules: boolean[][], isFunc: boolean[][], cx: number, cy: number): void {
	const size = modules.length;
	for (let dy = -4; dy <= 4; dy++) {
		for (let dx = -4; dx <= 4; dx++) {
			const x = cx + dx;
			const y = cy + dy;
			if (x < 0 || x >= size || y < 0 || y >= size) continue;
			const dist = Math.max(Math.abs(dx), Math.abs(dy));
			isFunc[y]![x] = true;
			modules[y]![x] = dist !== 2 && dist !== 4;
		}
	}
}

function drawAlignment(modules: boolean[][], isFunc: boolean[][], cx: number, cy: number): void {
	for (let dy = -2; dy <= 2; dy++) {
		for (let dx = -2; dx <= 2; dx++) {
			const dist = Math.max(Math.abs(dx), Math.abs(dy));
			isFunc[cy + dy]![cx + dx] = true;
			modules[cy + dy]![cx + dx] = dist !== 1;
		}
	}
}

function drawFormatBits(
	modules: boolean[][],
	isFunc: boolean[][],
	ecLevel: QrEcLevel,
	mask: number
): void {
	const size = modules.length;
	const bits = bchFormatBits(EC_FORMAT_BITS[ecLevel], mask);
	// First copy around top-left finder (ISO/IEC 18004 Figure 25):
	// bits 0..5 at col 8 rows 0..5, bit 6 at (8,7), bit 7 at (8,8), bit 8 at (7,8),
	// bits 9..14 at row 8 cols 5..0.
	for (let i = 0; i <= 5; i++) {
		const v = ((bits >>> i) & 1) !== 0;
		isFunc[i]![8] = true;
		modules[i]![8] = v;
	}
	isFunc[7]![8] = true;
	modules[7]![8] = ((bits >>> 6) & 1) !== 0;
	isFunc[8]![8] = true;
	modules[8]![8] = ((bits >>> 7) & 1) !== 0;
	isFunc[8]![7] = true;
	modules[8]![7] = ((bits >>> 8) & 1) !== 0;
	for (let i = 9; i < 15; i++) {
		const v = ((bits >>> i) & 1) !== 0;
		isFunc[8]![14 - i] = true;
		modules[8]![14 - i] = v;
	}

	// Second copy around top-right and bottom-left finders
	for (let i = 0; i < 8; i++) {
		const v = ((bits >>> i) & 1) !== 0;
		isFunc[8]![size - 1 - i] = true;
		modules[8]![size - 1 - i] = v;
	}
	for (let i = 8; i < 15; i++) {
		const v = ((bits >>> i) & 1) !== 0;
		isFunc[size - 15 + i]![8] = true;
		modules[size - 15 + i]![8] = v;
	}
	// Fixed dark module
	isFunc[size - 8]![8] = true;
	modules[size - 8]![8] = true;
}

function drawVersionBits(modules: boolean[][], isFunc: boolean[][], version: number): void {
	if (version < 7) return;
	const size = modules.length;
	const bits = bchVersionBits(version);
	for (let i = 0; i < 18; i++) {
		const v = ((bits >>> i) & 1) !== 0;
		const a = size - 11 + (i % 3);
		const b = Math.floor(i / 3);
		isFunc[b]![a] = true;
		modules[b]![a] = v;
		isFunc[a]![b] = true;
		modules[a]![b] = v;
	}
}

function maskBit(mask: number, x: number, y: number): boolean {
	switch (mask) {
		case 0:
			return (x + y) % 2 === 0;
		case 1:
			return y % 2 === 0;
		case 2:
			return x % 3 === 0;
		case 3:
			return (x + y) % 3 === 0;
		case 4:
			return (Math.floor(y / 2) + Math.floor(x / 3)) % 2 === 0;
		case 5:
			return ((x * y) % 2) + ((x * y) % 3) === 0;
		case 6:
			return (((x * y) % 2) + ((x * y) % 3)) % 2 === 0;
		default:
			return (((x + y) % 2) + ((x * y) % 3)) % 2 === 0;
	}
}

// ISO/IEC 18004 Section 7.8.3.1 Rule 3 finder-like 11-module patterns:
// 10111010000 (0x5d0) and 00001011101 (0x05d).
const FINDER_LIKE_A = 0b10111010000;
const FINDER_LIKE_B = 0b00001011101;
const WINDOW_11_MASK = 0x7ff;

function penaltyScore(modules: boolean[][]): number {
	const n = modules.length;
	let penalty = 0;

	// Rule 1 (adjacent runs >= 5) and Rule 3 (finder-like 1:1:3:1:1 + 4 light) across rows
	for (let y = 0; y < n; y++) {
		const row = modules[y]!;
		let run = 1;
		let window = row[0] ? 1 : 0;
		for (let x = 1; x < n; x++) {
			const cell = row[x]!;
			if (cell === row[x - 1]) {
				run++;
				if (run === 5) penalty += 3;
				else if (run > 5) penalty += 1;
			} else {
				run = 1;
			}
			window = ((window << 1) | (cell ? 1 : 0)) & WINDOW_11_MASK;
			if (x >= 10 && (window === FINDER_LIKE_A || window === FINDER_LIKE_B)) {
				penalty += 40;
			}
		}
	}

	// Rule 1 and Rule 3 across columns
	for (let x = 0; x < n; x++) {
		let run = 1;
		let window = modules[0]![x] ? 1 : 0;
		for (let y = 1; y < n; y++) {
			const cell = modules[y]![x]!;
			if (cell === modules[y - 1]![x]) {
				run++;
				if (run === 5) penalty += 3;
				else if (run > 5) penalty += 1;
			} else {
				run = 1;
			}
			window = ((window << 1) | (cell ? 1 : 0)) & WINDOW_11_MASK;
			if (y >= 10 && (window === FINDER_LIKE_A || window === FINDER_LIKE_B)) {
				penalty += 40;
			}
		}
	}

	// Rule 2: 2x2 same-color blocks
	for (let y = 0; y < n - 1; y++) {
		for (let x = 0; x < n - 1; x++) {
			const c = modules[y]![x];
			if (c === modules[y]![x + 1] && c === modules[y + 1]![x] && c === modules[y + 1]![x + 1]) {
				penalty += 3;
			}
		}
	}

	// Rule 4: dark ratio balance
	let dark = 0;
	for (let y = 0; y < n; y++) {
		for (let x = 0; x < n; x++) if (modules[y]![x]) dark++;
	}
	const k = Math.floor(Math.abs(dark * 20 - n * n * 10) / (n * n));
	penalty += k * 10;
	return penalty;
}

/** Encode a UTF-8 string (e.g. an `otpauth://totp/...` URI) as a QR code matrix + SVG path. */
export function encodeQrCode(text: string, quietZone = 4, ecLevel: QrEcLevel = 'M'): QrMatrix {
	if (!Number.isInteger(quietZone) || quietZone < 0) {
		throw new RangeError('quietZone must be a non-negative integer');
	}
	const bytes = new TextEncoder().encode(text);
	const version = pickVersion(bytes.length, ecLevel);
	const size = version * 4 + 17;
	const codewords = buildCodewords(bytes, version, ecLevel);

	const base = createGrid(size);
	const isFunc = createGrid(size);

	// Timing patterns
	for (let i = 0; i < size; i++) {
		isFunc[6]![i] = true;
		base[6]![i] = i % 2 === 0;
		isFunc[i]![6] = true;
		base[i]![6] = i % 2 === 0;
	}

	// Finder patterns
	drawFinder(base, isFunc, 3, 3);
	drawFinder(base, isFunc, size - 4, 3);
	drawFinder(base, isFunc, 3, size - 4);

	// Alignment patterns
	const centers = ALIGNMENT_POSITIONS[version - 1]!;
	for (let i = 0; i < centers.length; i++) {
		for (let j = 0; j < centers.length; j++) {
			const last = centers.length - 1;
			if ((i === 0 && j === 0) || (i === 0 && j === last) || (i === last && j === 0)) continue;
			drawAlignment(base, isFunc, centers[j]!, centers[i]!);
		}
	}

	// Reserve format & version areas before placing data bits
	drawFormatBits(base, isFunc, ecLevel, 0);
	drawVersionBits(base, isFunc, version);

	// Place codeword bits in zigzag columns right-to-left
	let bitIdx = 0;
	const totalBits = codewords.length * 8;
	for (let right = size - 1; right >= 1; right -= 2) {
		if (right === 6) right = 5;
		const upward = ((right + 1) & 2) === 0;
		for (let vert = 0; vert < size; vert++) {
			const y = upward ? size - 1 - vert : vert;
			for (let j = 0; j < 2; j++) {
				const x = right - j;
				if (isFunc[y]![x]) continue;
				let dark = false;
				if (bitIdx < totalBits) {
					dark = ((codewords[bitIdx >>> 3]! >>> (7 - (bitIdx & 7))) & 1) !== 0;
					bitIdx++;
				}
				base[y]![x] = dark;
			}
		}
	}

	// Evaluate all 8 mask patterns and pick the lowest penalty
	let bestPenalty = Number.POSITIVE_INFINITY;
	let bestModules = base;

	for (let mask = 0; mask < 8; mask++) {
		const cand = base.map((row) => row.slice());
		for (let y = 0; y < size; y++) {
			for (let x = 0; x < size; x++) {
				if (!isFunc[y]![x] && maskBit(mask, x, y)) cand[y]![x] = !cand[y]![x];
			}
		}
		drawFormatBits(cand, isFunc, ecLevel, mask);
		const score = penaltyScore(cand);
		if (score < bestPenalty) {
			bestPenalty = score;
			bestModules = cand;
		}
	}

	// Build compact horizontal run SVG path
	const cmds: string[] = [];
	for (let y = 0; y < size; y++) {
		let x = 0;
		while (x < size) {
			if (!bestModules[y]![x]) {
				x++;
				continue;
			}
			const start = x;
			while (x < size && bestModules[y]![x]) x++;
			const len = x - start;
			cmds.push(`M${start + quietZone} ${y + quietZone}h${len}v1h-${len}z`);
		}
	}

	const total = size + quietZone * 2;
	return {
		version,
		ecLevel,
		size,
		quietZone,
		modules: bestModules,
		viewBox: `0 0 ${total} ${total}`,
		path: cmds.join('')
	};
}
