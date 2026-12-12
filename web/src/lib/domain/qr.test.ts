import { describe, expect, it } from 'vitest';
import { encodeQrCode, type QrEcLevel, type QrMatrix } from './qr.js';
import { Sha256, sha256Hex } from './sha256.js';

// ============================================================================
// Independent ISO/IEC 18004 Reference Decoder (test-only, zero shared code)
// ============================================================================

interface DecodedQr {
	version: number;
	ecLevel: QrEcLevel;
	mask: number;
	formatCopy1: number;
	formatCopy2: number;
	versionCopyTopRight: number | null;
	versionCopyBottomLeft: number | null;
	rawCodewords: Uint8Array;
	remainderBits: number[];
	syndromesBeforeCorrection: number[][];
	errorsCorrectedPerBlock: number[];
	dataCodewords: Uint8Array;
	mode: number;
	byteLength: number;
	payloadBytes: Uint8Array;
	text: string;
}

/** ISO/IEC 18004 Table 12: 2-bit format indicator -> EC level. */
const FORMAT_EC_MAP: Record<number, QrEcLevel> = {
	0b01: 'L',
	0b00: 'M',
	0b11: 'Q',
	0b10: 'H'
};

/** ISO/IEC 18004 Table 9: [ecCodewordsPerBlock, g1Blocks, g1Data, g2Blocks, g2Data] for v1..v15. */
type BlockSpec = readonly [number, number, number, number, number];

const ISO_TABLE_9: Record<QrEcLevel, readonly BlockSpec[]> = {
	L: [
		[7, 1, 19, 0, 0],
		[10, 1, 34, 0, 0],
		[15, 1, 55, 0, 0],
		[20, 1, 80, 0, 0],
		[26, 1, 108, 0, 0],
		[18, 2, 68, 0, 0],
		[20, 2, 78, 0, 0],
		[24, 2, 97, 0, 0],
		[30, 2, 116, 0, 0],
		[18, 2, 68, 2, 69],
		[20, 4, 81, 0, 0],
		[24, 2, 92, 2, 93],
		[26, 4, 107, 0, 0],
		[30, 3, 115, 1, 116],
		[22, 5, 87, 1, 88]
	],
	M: [
		[10, 1, 16, 0, 0],
		[16, 1, 28, 0, 0],
		[26, 1, 44, 0, 0],
		[18, 2, 32, 0, 0],
		[24, 2, 43, 0, 0],
		[16, 4, 27, 0, 0],
		[18, 4, 31, 0, 0],
		[22, 2, 38, 2, 39],
		[22, 3, 36, 2, 37],
		[26, 4, 43, 1, 44],
		[30, 1, 50, 4, 51],
		[22, 6, 36, 2, 37],
		[22, 8, 37, 1, 38],
		[24, 4, 40, 5, 41],
		[24, 5, 41, 5, 42]
	],
	Q: [
		[13, 1, 13, 0, 0],
		[22, 1, 22, 0, 0],
		[18, 2, 17, 0, 0],
		[26, 2, 24, 0, 0],
		[18, 2, 15, 2, 16],
		[24, 4, 19, 0, 0],
		[18, 2, 14, 4, 15],
		[22, 4, 18, 2, 19],
		[20, 4, 16, 4, 17],
		[24, 6, 19, 2, 20],
		[28, 4, 22, 4, 23],
		[26, 4, 20, 6, 21],
		[24, 8, 20, 4, 21],
		[20, 11, 16, 5, 17],
		[30, 5, 24, 7, 25]
	],
	H: [
		[17, 1, 9, 0, 0],
		[28, 1, 16, 0, 0],
		[22, 2, 13, 0, 0],
		[16, 4, 9, 0, 0],
		[22, 2, 11, 2, 12],
		[28, 4, 15, 0, 0],
		[26, 4, 13, 1, 14],
		[26, 4, 14, 2, 15],
		[24, 4, 12, 4, 13],
		[28, 6, 15, 2, 16],
		[24, 3, 12, 8, 13],
		[28, 7, 14, 4, 15],
		[22, 12, 11, 4, 12],
		[24, 11, 12, 5, 13],
		[24, 11, 12, 7, 13]
	]
};

/** ISO/IEC 18004 Table 1: remainder bits for versions 1..15. */
const ISO_REMAINDER_BITS = [0, 7, 7, 7, 7, 7, 0, 0, 0, 0, 0, 0, 0, 3, 3] as const;

/** ISO/IEC 18004 Annex E: alignment pattern coordinates for versions 1..15. */
const ISO_ALIGNMENT_CENTERS: readonly (readonly number[])[] = [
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
	[6, 30, 54],
	[6, 32, 58],
	[6, 34, 62],
	[6, 26, 46, 66],
	[6, 26, 48, 70]
];

/** Independent GF(256) arithmetic over primitive polynomial x^8 + x^4 + x^3 + x^2 + 1 (0x11d). */
const DEC_EXP = new Uint8Array(512);
const DEC_LOG = new Uint8Array(256);
{
	let v = 1;
	for (let i = 0; i < 255; i++) {
		DEC_EXP[i] = v;
		DEC_LOG[v] = i;
		v = v & 0x80 ? ((v << 1) ^ 0x11d) & 0xff : v << 1;
	}
	for (let i = 255; i < 512; i++) DEC_EXP[i] = DEC_EXP[i - 255]!;
}

function decMul(a: number, b: number): number {
	return a === 0 || b === 0 ? 0 : DEC_EXP[DEC_LOG[a]! + DEC_LOG[b]!]!;
}

function decDiv(a: number, b: number): number {
	if (b === 0) throw new Error('GF(256) division by zero');
	if (a === 0) return 0;
	return DEC_EXP[(DEC_LOG[a]! + 255 - DEC_LOG[b]!) % 255]!;
}

function decPow(a: number, exp: number): number {
	if (exp === 0) return 1;
	if (a === 0) return 0;
	return DEC_EXP[(DEC_LOG[a]! * exp) % 255]!;
}

function polyModGf2(dividend: number, divisor: number, divisorDeg: number): number {
	let rem = dividend;
	for (let bit = 30; bit >= divisorDeg; bit--) {
		if ((rem >>> bit) & 1) {
			rem ^= divisor << (bit - divisorDeg);
		}
	}
	return rem;
}

/**
 * Independent Reed-Solomon decoder (Berlekamp-Massey + Chien search + Forney)
 * over GF(256) with generator g(x) = prod_{i=0}^{nsym-1} (x - alpha^i).
 */
function rsDecodeBlock(
	received: Uint8Array,
	nsym: number
): { corrected: Uint8Array; syndromes: number[]; errorsCorrected: number } {
	const n = received.length;
	const computeSyndromes = (cw: Uint8Array): number[] => {
		const s: number[] = [];
		for (let j = 0; j < nsym; j++) {
			const root = DEC_EXP[j]!;
			let acc = 0;
			for (let i = 0; i < n; i++) {
				acc = decMul(acc, root) ^ cw[i]!;
			}
			s.push(acc);
		}
		return s;
	};

	const syndromes = computeSyndromes(received);
	if (syndromes.every((v) => v === 0)) {
		return { corrected: received.slice(), syndromes, errorsCorrected: 0 };
	}

	// Berlekamp-Massey to find error locator polynomial Lambda(x)
	const c = [1];
	let b = [1];
	let l = 0;
	let m = 1;
	let bb = 1;

	for (let step = 0; step < nsym; step++) {
		let d = syndromes[step]!;
		for (let i = 1; i <= l; i++) {
			d ^= decMul(c[i] ?? 0, syndromes[step - i]!);
		}
		if (d === 0) {
			m++;
		} else {
			const t = c.slice();
			const coef = decDiv(d, bb);
			while (c.length < b.length + m) c.push(0);
			for (let i = 0; i < b.length; i++) {
				c[i + m] = (c[i + m] ?? 0) ^ decMul(coef, b[i]!);
			}
			if (2 * l <= step) {
				l = step + 1 - l;
				b = t;
				bb = d;
				m = 1;
			} else {
				m++;
			}
		}
	}

	while (c.length > 1 && c[c.length - 1] === 0) c.pop();
	const numErrors = c.length - 1;
	if (numErrors !== l || numErrors === 0 || numErrors * 2 > nsym) {
		throw new Error(`Uncorrectable RS block (locator degree ${numErrors}, L=${l}, nsym=${nsym})`);
	}

	// Chien search: find byte indices where Lambda(alpha^{-(n-1-idx)}) === 0
	const errorPositions: Array<{ idx: number; x: number; xInv: number }> = [];
	for (let idx = 0; idx < n; idx++) {
		const power = n - 1 - idx;
		const x = DEC_EXP[power]!;
		const xInv = DEC_EXP[(255 - power) % 255]!;
		let evalVal = 0;
		for (let i = 0; i <= numErrors; i++) {
			evalVal ^= decMul(c[i]!, decPow(xInv, i));
		}
		if (evalVal === 0) {
			errorPositions.push({ idx, x, xInv });
		}
	}
	if (errorPositions.length !== numErrors) {
		throw new Error(
			`Chien search root mismatch (found ${errorPositions.length}, expected ${numErrors})`
		);
	}

	// Error evaluator polynomial Omega(x) = S(x) * Lambda(x) mod x^nsym
	const omega = new Array<number>(nsym).fill(0);
	for (let i = 0; i < nsym; i++) {
		let sum = 0;
		for (let j = 0; j <= Math.min(i, numErrors); j++) {
			sum ^= decMul(c[j]!, syndromes[i - j]!);
		}
		omega[i] = sum;
	}

	// Forney algorithm (fcr = 0): e = X * Omega(X^{-1}) / Lambda'(X^{-1})
	const corrected = received.slice();
	for (const { idx, x, xInv } of errorPositions) {
		let num = 0;
		for (let i = 0; i < nsym; i++) {
			num ^= decMul(omega[i]!, decPow(xInv, i));
		}
		let denom = 0;
		for (let i = 1; i <= numErrors; i += 2) {
			denom ^= decMul(c[i]!, decPow(xInv, i - 1));
		}
		const magnitude = decMul(x, decDiv(num, denom));
		corrected[idx] = corrected[idx]! ^ magnitude;
	}

	const afterSyndromes = computeSyndromes(corrected);
	if (!afterSyndromes.every((v) => v === 0)) {
		throw new Error('RS correction failed residual syndrome check');
	}
	return { corrected, syndromes, errorsCorrected: numErrors };
}

function isoMaskCondition(mask: number, row: number, col: number): boolean {
	switch (mask) {
		case 0:
			return (row + col) % 2 === 0;
		case 1:
			return row % 2 === 0;
		case 2:
			return col % 3 === 0;
		case 3:
			return (row + col) % 3 === 0;
		case 4:
			return (Math.floor(row / 2) + Math.floor(col / 3)) % 2 === 0;
		case 5:
			return ((row * col) % 2) + ((row * col) % 3) === 0;
		case 6:
			return (((row * col) % 2) + ((row * col) % 3)) % 2 === 0;
		case 7:
			return (((row + col) % 2) + ((row * col) % 3)) % 2 === 0;
		default:
			throw new Error(`Invalid mask pattern ${mask}`);
	}
}

/** Verify all ISO/IEC 18004 structural patterns on a rendered matrix. */
function verifyStructuralPatterns(modules: boolean[][], version: number): void {
	const size = modules.length;
	expect(size).toBe(version * 4 + 17);

	// 1. Three 7x7 finder patterns + 1-module light separators
	const finderOrigins: readonly [number, number][] = [
		[0, 0],
		[size - 7, 0],
		[0, size - 7]
	];
	for (const [fx, fy] of finderOrigins) {
		for (let dy = -1; dy <= 7; dy++) {
			for (let dx = -1; dx <= 7; dx++) {
				const x = fx + dx;
				const y = fy + dy;
				if (x < 0 || x >= size || y < 0 || y >= size) continue;
				const isSeparator = dx === -1 || dx === 7 || dy === -1 || dy === 7;
				if (isSeparator) {
					expect(modules[y]![x], `separator at (${x},${y})`).toBe(false);
				} else {
					const distFromCenter = Math.max(Math.abs(dx - 3), Math.abs(dy - 3));
					const expectedDark = distFromCenter !== 2;
					expect(modules[y]![x], `finder at (${x},${y})`).toBe(expectedDark);
				}
			}
		}
	}

	// 2. Timing patterns (row 6 and col 6 between finder separators)
	for (let i = 8; i < size - 8; i++) {
		expect(modules[6]![i], `horizontal timing at (${i},6)`).toBe(i % 2 === 0);
		expect(modules[i]![6], `vertical timing at (6,${i})`).toBe(i % 2 === 0);
	}

	// 3. Fixed dark module at (8, 4*version + 9) === (8, size - 8)
	expect(modules[4 * version + 9]![8], 'fixed dark module').toBe(true);

	// 4. Alignment patterns (5x5) for version >= 2
	const centers = ISO_ALIGNMENT_CENTERS[version - 1]!;
	for (let r = 0; r < centers.length; r++) {
		for (let c = 0; c < centers.length; c++) {
			const last = centers.length - 1;
			if ((r === 0 && c === 0) || (r === 0 && c === last) || (r === last && c === 0)) continue;
			const cx = centers[c]!;
			const cy = centers[r]!;
			for (let dy = -2; dy <= 2; dy++) {
				for (let dx = -2; dx <= 2; dx++) {
					const dist = Math.max(Math.abs(dx), Math.abs(dy));
					expect(modules[cy + dy]![cx + dx], `alignment (${cx},${cy}) offset (${dx},${dy})`).toBe(
						dist !== 1
					);
				}
			}
		}
	}
}

/** Build an independent map of function (non-data) modules directly from ISO/IEC 18004 layout. */
function buildFunctionMask(version: number): boolean[][] {
	const size = version * 4 + 17;
	const fn = Array.from({ length: size }, () => Array<boolean>(size).fill(false));
	const markRect = (x0: number, y0: number, w: number, h: number) => {
		for (let y = y0; y < y0 + h; y++) {
			for (let x = x0; x < x0 + w; x++) {
				fn[y]![x] = true;
			}
		}
	};

	// Finder + separator + format areas around top-left, top-right, bottom-left
	markRect(0, 0, 9, 9);
	markRect(size - 8, 0, 8, 9);
	markRect(0, size - 8, 9, 8);

	// Timing strips
	for (let i = 0; i < size; i++) {
		fn[6]![i] = true;
		fn[i]![6] = true;
	}

	// Alignment patterns
	const centers = ISO_ALIGNMENT_CENTERS[version - 1]!;
	for (let r = 0; r < centers.length; r++) {
		for (let c = 0; c < centers.length; c++) {
			const last = centers.length - 1;
			if ((r === 0 && c === 0) || (r === 0 && c === last) || (r === last && c === 0)) continue;
			markRect(centers[c]! - 2, centers[r]! - 2, 5, 5);
		}
	}

	// Version information blocks (v7+)
	if (version >= 7) {
		markRect(size - 11, 0, 3, 6);
		markRect(0, size - 11, 6, 3);
	}
	return fn;
}

/** Independently decode a rendered QR module grid per ISO/IEC 18004. */
function decodeQrMatrix(modules: boolean[][]): DecodedQr {
	const size = modules.length;
	if ((size - 17) % 4 !== 0) {
		throw new Error(`Invalid QR matrix dimension: ${size}`);
	}
	const version = (size - 17) / 4;
	if (version < 1 || version > 15) {
		throw new Error(`Unsupported QR version: ${version}`);
	}

	// 1. Read Format Info Copy 1 (bits 0..14 around top-left finder, Figure 25)
	const copy1Coords: readonly [number, number][] = [
		[8, 0],
		[8, 1],
		[8, 2],
		[8, 3],
		[8, 4],
		[8, 5],
		[8, 7],
		[8, 8],
		[7, 8],
		[5, 8],
		[4, 8],
		[3, 8],
		[2, 8],
		[1, 8],
		[0, 8]
	];
	let formatCopy1 = 0;
	for (let bit = 0; bit < 15; bit++) {
		const [x, y] = copy1Coords[bit]!;
		if (modules[y]![x]) formatCopy1 |= 1 << bit;
	}

	// 2. Read Format Info Copy 2 (bits 0..7 top-right row 8, bits 8..14 bottom-left col 8)
	let formatCopy2 = 0;
	for (let bit = 0; bit < 8; bit++) {
		if (modules[8]![size - 1 - bit]) formatCopy2 |= 1 << bit;
	}
	for (let bit = 8; bit < 15; bit++) {
		if (modules[size - 15 + bit]![8]) formatCopy2 |= 1 << bit;
	}
	if (formatCopy1 !== formatCopy2) {
		throw new Error(
			`Format info copies disagree: 0x${formatCopy1.toString(16)} vs 0x${formatCopy2.toString(16)}`
		);
	}

	// Unmask with ISO mask 0x5412 and verify BCH(15, 5) remainder modulo 0x537
	const unmaskedFormat = formatCopy1 ^ 0x5412;
	if (polyModGf2(unmaskedFormat, 0x537, 10) !== 0) {
		throw new Error(`Format info failed BCH(15,5) check: 0x${unmaskedFormat.toString(16)}`);
	}
	const ecBits = (unmaskedFormat >>> 13) & 0b11;
	const mask = (unmaskedFormat >>> 10) & 0b111;
	const ecLevel = FORMAT_EC_MAP[ecBits]!;

	// 3. Read & verify Version Info (v7+, BCH(18, 6) modulo 0x1f25)
	let versionCopyTopRight: number | null = null;
	let versionCopyBottomLeft: number | null = null;
	if (version >= 7) {
		let tr = 0;
		let bl = 0;
		for (let bit = 0; bit < 18; bit++) {
			const row = Math.floor(bit / 3);
			const col = size - 11 + (bit % 3);
			if (modules[row]![col]) tr |= 1 << bit;
			if (modules[col]![row]) bl |= 1 << bit;
		}
		if (tr !== bl) {
			throw new Error(`Version info copies disagree: 0x${tr.toString(16)} vs 0x${bl.toString(16)}`);
		}
		if (polyModGf2(tr, 0x1f25, 12) !== 0) {
			throw new Error(`Version info failed BCH(18,6) check: 0x${tr.toString(16)}`);
		}
		const decodedVersion = tr >>> 12;
		if (decodedVersion !== version) {
			throw new Error(`Version info ${decodedVersion} mismatches matrix version ${version}`);
		}
		versionCopyTopRight = tr;
		versionCopyBottomLeft = bl;
	}

	// 4. Unmask data modules and extract bitstream via ISO/IEC 18004 zigzag traversal
	const isFn = buildFunctionMask(version);
	const rawBits: number[] = [];
	let goingUp = true;
	for (let colRight = size - 1; colRight > 0; colRight -= 2) {
		if (colRight === 6) colRight = 5;
		for (let step = 0; step < size; step++) {
			const row = goingUp ? size - 1 - step : step;
			for (const col of [colRight, colRight - 1]) {
				if (isFn[row]![col]) continue;
				const dark = modules[row]![col]!;
				const unmasked = isoMaskCondition(mask, row, col) ? !dark : dark;
				rawBits.push(unmasked ? 1 : 0);
			}
		}
		goingUp = !goingUp;
	}

	const [ecPerBlock, g1Blocks, g1Data, g2Blocks, g2Data] = ISO_TABLE_9[ecLevel][version - 1]!;
	const totalCodewords = g1Blocks * (g1Data + ecPerBlock) + g2Blocks * (g2Data + ecPerBlock);
	const expectedRemainder = ISO_REMAINDER_BITS[version - 1]!;
	if (rawBits.length !== totalCodewords * 8 + expectedRemainder) {
		throw new Error(
			`Bit count mismatch: extracted ${rawBits.length}, expected ${totalCodewords * 8 + expectedRemainder}`
		);
	}

	const rawCodewords = new Uint8Array(totalCodewords);
	for (let i = 0; i < totalCodewords; i++) {
		let byte = 0;
		for (let b = 0; b < 8; b++) {
			byte = (byte << 1) | rawBits[i * 8 + b]!;
		}
		rawCodewords[i] = byte;
	}
	const remainderBits = rawBits.slice(totalCodewords * 8);

	// 5. De-interleave into RS blocks and RS-decode each block
	const totalBlocks = g1Blocks + g2Blocks;
	const dataBlocks: Uint8Array[] = [];
	const ecBlocks: Uint8Array[] = [];
	for (let i = 0; i < g1Blocks; i++) {
		dataBlocks.push(new Uint8Array(g1Data));
		ecBlocks.push(new Uint8Array(ecPerBlock));
	}
	for (let i = 0; i < g2Blocks; i++) {
		dataBlocks.push(new Uint8Array(g2Data));
		ecBlocks.push(new Uint8Array(ecPerBlock));
	}

	let cursor = 0;
	const maxDataLen = Math.max(g1Data, g2Data);
	for (let pos = 0; pos < maxDataLen; pos++) {
		for (let blk = 0; blk < totalBlocks; blk++) {
			if (pos < dataBlocks[blk]!.length) {
				dataBlocks[blk]![pos] = rawCodewords[cursor++]!;
			}
		}
	}
	for (let pos = 0; pos < ecPerBlock; pos++) {
		for (let blk = 0; blk < totalBlocks; blk++) {
			ecBlocks[blk]![pos] = rawCodewords[cursor++]!;
		}
	}

	const syndromesBeforeCorrection: number[][] = [];
	const errorsCorrectedPerBlock: number[] = [];
	const totalDataLen = g1Blocks * g1Data + g2Blocks * g2Data;
	const dataCodewords = new Uint8Array(totalDataLen);
	let dataOffset = 0;

	for (let blk = 0; blk < totalBlocks; blk++) {
		const dLen = dataBlocks[blk]!.length;
		const full = new Uint8Array(dLen + ecPerBlock);
		full.set(dataBlocks[blk]!, 0);
		full.set(ecBlocks[blk]!, dLen);
		const { corrected, syndromes, errorsCorrected } = rsDecodeBlock(full, ecPerBlock);
		syndromesBeforeCorrection.push(syndromes);
		errorsCorrectedPerBlock.push(errorsCorrected);
		dataCodewords.set(corrected.subarray(0, dLen), dataOffset);
		dataOffset += dLen;
	}

	// 6. Parse Byte-mode bitstream: 4-bit mode, 8/16-bit length, payload, terminator, pad bytes
	let bitPos = 0;
	const totalDataBits = dataCodewords.length * 8;
	const readBits = (count: number): number => {
		if (bitPos + count > totalDataBits) {
			throw new Error(`Bitstream underrun reading ${count} bits at ${bitPos}/${totalDataBits}`);
		}
		let v = 0;
		for (let i = 0; i < count; i++) {
			const bit = (dataCodewords[bitPos >>> 3]! >>> (7 - (bitPos & 7))) & 1;
			v = (v << 1) | bit;
			bitPos++;
		}
		return v;
	};

	const mode = readBits(4);
	if (mode !== 0b0100) {
		throw new Error(`Expected Byte mode (0b0100), got 0b${mode.toString(2)}`);
	}
	const countBits = version <= 9 ? 8 : 16;
	const byteLength = readBits(countBits);
	const payloadBytes = new Uint8Array(byteLength);
	for (let i = 0; i < byteLength; i++) {
		payloadBytes[i] = readBits(8);
	}

	// Verify terminator (up to 4 zero bits) and zero padding to next byte boundary
	const remainingDataBits = totalDataBits - bitPos;
	const termBits = Math.min(4, remainingDataBits);
	if (termBits > 0) {
		const termVal = readBits(termBits);
		if (termVal !== 0) {
			throw new Error(`Non-zero terminator bits: 0b${termVal.toString(2)}`);
		}
	}
	const alignBits = (8 - (bitPos % 8)) % 8;
	if (alignBits > 0) {
		const padBits = readBits(alignBits);
		if (padBits !== 0) {
			throw new Error(`Non-zero byte-alignment bits: 0b${padBits.toString(2)}`);
		}
	}

	// Verify ISO/IEC 18004 alternating 0xEC / 0x11 pad codewords
	let expectEc = true;
	while (bitPos < totalDataBits) {
		const padByte = readBits(8);
		const expected = expectEc ? 0xec : 0x11;
		if (padByte !== expected) {
			throw new Error(
				`Invalid pad codeword at byte ${bitPos / 8 - 1}: got 0x${padByte.toString(16)}, expected 0x${expected.toString(16)}`
			);
		}
		expectEc = !expectEc;
	}

	const text = new TextDecoder('utf-8', { fatal: true }).decode(payloadBytes);
	return {
		version,
		ecLevel,
		mask,
		formatCopy1,
		formatCopy2,
		versionCopyTopRight,
		versionCopyBottomLeft,
		rawCodewords,
		remainderBits,
		syndromesBeforeCorrection,
		errorsCorrectedPerBlock,
		dataCodewords,
		mode,
		byteLength,
		payloadBytes,
		text
	};
}

/** Independently rasterize the SVG `<path d="...">` string back into a boolean matrix. */
function rasterizeSvgPath(qr: QrMatrix): boolean[][] {
	const total = qr.size + qr.quietZone * 2;
	expect(qr.viewBox).toBe(`0 0 ${total} ${total}`);

	const grid = Array.from({ length: qr.size }, () => Array<boolean>(qr.size).fill(false));
	const re = /M(\d+) (\d+)h(\d+)v1h-(\d+)z/g;
	let matchedLen = 0;
	let match: RegExpExecArray | null;
	while ((match = re.exec(qr.path)) !== null) {
		matchedLen += match[0].length;
		const x = Number(match[1]) - qr.quietZone;
		const y = Number(match[2]) - qr.quietZone;
		const len = Number(match[3]);
		const back = Number(match[4]);
		expect(back).toBe(len);
		expect(y).toBeGreaterThanOrEqual(0);
		expect(y).toBeLessThan(qr.size);
		expect(x).toBeGreaterThanOrEqual(0);
		expect(x + len).toBeLessThanOrEqual(qr.size);
		for (let dx = 0; dx < len; dx++) {
			expect(grid[y]![x + dx], `overlapping SVG rect at (${x + dx},${y})`).toBe(false);
			grid[y]![x + dx] = true;
		}
	}
	expect(matchedLen).toBe(qr.path.length);
	return grid;
}

/** Compute exact ISO/IEC 18004 Byte-mode capacity in bytes for a (version, ecLevel) pair. */
function isoByteCapacity(version: number, ecLevel: QrEcLevel): number {
	const [, g1b, g1d, g2b, g2d] = ISO_TABLE_9[ecLevel][version - 1]!;
	const dataBytes = g1b * g1d + g2b * g2d;
	const headerBytes = version <= 9 ? 2 : 3; // 4-bit mode + 8/16-bit count + 4-bit aligned overhead
	return dataBytes - headerBytes;
}

/** Return the (x, y) matrix coordinates of every bit belonging to a given raw codeword index. */
function codewordBitCoords(version: number, codewordIdx: number): Array<[number, number]> {
	const size = version * 4 + 17;
	const isFn = buildFunctionMask(version);
	const startBit = codewordIdx * 8;
	const endBit = startBit + 8;
	const coords: Array<[number, number]> = [];
	let bitNum = 0;
	let goingUp = true;

	for (let colRight = size - 1; colRight > 0; colRight -= 2) {
		if (colRight === 6) colRight = 5;
		for (let step = 0; step < size; step++) {
			const row = goingUp ? size - 1 - step : step;
			for (const col of [colRight, colRight - 1]) {
				if (isFn[row]![col]) continue;
				if (bitNum >= startBit && bitNum < endBit) {
					coords.push([col, row]);
				}
				bitNum++;
				if (bitNum >= endBit) return coords;
			}
		}
		goingUp = !goingUp;
	}
	return coords;
}

function assertCleanDecode(qr: QrMatrix, expectedText: string, expectedEc: QrEcLevel): DecodedQr {
	verifyStructuralPatterns(qr.modules, qr.version);
	const fromSvg = rasterizeSvgPath(qr);
	expect(fromSvg).toEqual(qr.modules);

	const decoded = decodeQrMatrix(qr.modules);
	expect(decoded.version).toBe(qr.version);
	expect(decoded.ecLevel).toBe(expectedEc);
	expect(decoded.formatCopy1).toBe(decoded.formatCopy2);
	if (qr.version >= 7) {
		expect(decoded.versionCopyTopRight).not.toBeNull();
		expect(decoded.versionCopyTopRight).toBe(decoded.versionCopyBottomLeft);
	} else {
		expect(decoded.versionCopyTopRight).toBeNull();
	}
	expect(decoded.remainderBits.every((b) => b === 0)).toBe(true);
	for (const syn of decoded.syndromesBeforeCorrection) {
		expect(syn.every((v) => v === 0)).toBe(true);
	}
	expect(decoded.errorsCorrectedPerBlock.every((n) => n === 0)).toBe(true);
	expect(decoded.text).toBe(expectedText);
	return decoded;
}

// ============================================================================
// QR Encoder & ISO/IEC 18004 Reference Decoder Test Suite
// ============================================================================

describe('pure client-side QR SVG encoder (ISO/IEC 18004 verification)', () => {
	const sampleUri =
		'otpauth://totp/Testlab:alice@example.com?secret=JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP&issuer=Testlab';

	it('encodes and independently decodes realistic TOTP otpauth:// URIs across all 4 EC levels', () => {
		const uris = [
			'otpauth://totp/Lab:a@b.co?secret=JBSWY3DPEHPK3PXP&issuer=Lab',
			sampleUri,
			'otpauth://totp/Testlab%20Staging:security-admin+2fa@engineering.example.com?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Testlab%20Staging&algorithm=SHA256&digits=6&period=30',
			'otpauth://totp/Testlab%20QA:long.account.id.for.high.version@corp.example.org?secret=MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43UOV3HO6DZPI======&issuer=Testlab%20QA&algorithm=SHA512&digits=8&period=30'
		];

		for (const ecLevel of ['L', 'M', 'Q', 'H'] as const) {
			for (const uri of uris) {
				const qr = encodeQrCode(uri, 4, ecLevel);
				expect(qr.ecLevel).toBe(ecLevel);
				const decoded = assertCleanDecode(qr, uri, ecLevel);
				expect(decoded.payloadBytes).toEqual(new TextEncoder().encode(uri));
			}
		}
	});

	it('defaults to EC Level M and quietZone 4 and is deterministic', () => {
		const a = encodeQrCode('hello');
		const b = encodeQrCode('hello');
		expect(a.version).toBe(1);
		expect(a.ecLevel).toBe('M');
		expect(a.size).toBe(21);
		expect(a.quietZone).toBe(4);
		expect(a.path).toBe(b.path);
		assertCleanDecode(a, 'hello', 'M');
	});

	it('round-trips every QR version (1 through 15) across all 4 EC levels at exact boundary lengths', () => {
		const ecLevels: readonly QrEcLevel[] = ['L', 'M', 'Q', 'H'];

		for (const ecLevel of ecLevels) {
			for (let v = 1; v <= 15; v++) {
				const maxBytes = isoByteCapacity(v, ecLevel);
				const prevMax = v === 1 ? 0 : isoByteCapacity(v - 1, ecLevel);

				// Minimum length that lands in version v (prevMax + 1, or 0 for v1)
				const minLen = v === 1 ? 0 : prevMax + 1;
				const minPayload = 'A'.repeat(minLen);
				const qrMin = encodeQrCode(minPayload, 4, ecLevel);
				expect(qrMin.version, `min boundary v${v}-${ecLevel} (${minLen}B)`).toBe(v);
				assertCleanDecode(qrMin, minPayload, ecLevel);

				// Exact maximum byte capacity for version v (exercises v9->v10 8-bit/16-bit count switch too)
				const maxPayload = Array.from({ length: maxBytes }, (_, i) =>
					String.fromCharCode(33 + ((i * 7 + v) % 90))
				).join('');
				const qrMax = encodeQrCode(maxPayload, 4, ecLevel);
				expect(qrMax.version, `max boundary v${v}-${ecLevel} (${maxBytes}B)`).toBe(v);
				assertCleanDecode(qrMax, maxPayload, ecLevel);
			}
		}
	});

	it('matches ISO/IEC 18004 Annex D version info vectors for versions 7..15', () => {
		// Known ISO/IEC 18004 Table D.1 18-bit BCH(18,6) version codewords
		const expectedVersionBits: Record<number, number> = {
			7: 0x07c94,
			8: 0x085bc,
			9: 0x09a99,
			10: 0x0a4d3,
			11: 0x0bbf6,
			12: 0x0c762,
			13: 0x0d847,
			14: 0x0e60d,
			15: 0x0f928
		};

		for (let v = 7; v <= 15; v++) {
			const payload = 'v'.repeat(isoByteCapacity(v, 'M'));
			const qr = encodeQrCode(payload, 4, 'M');
			expect(qr.version).toBe(v);
			const decoded = assertCleanDecode(qr, payload, 'M');
			expect(decoded.versionCopyTopRight).toBe(expectedVersionBits[v]);
			expect(decoded.versionCopyBottomLeft).toBe(expectedVersionBits[v]);
		}
	});

	it('round-trips diverse UTF-8 payloads (empty, multi-byte, emoji, CJK, combining marks)', () => {
		const payloads = [
			'',
			'x',
			'Hello, World!',
			'café naïve résumé — “quotes”',
			'日本語テスト・中文测试・한국어',
			'🔐 Testlab 2FA 🚀 — otpauth://totp/ユーザー:alice@例え.jp?secret=JBSWY3DPEHPK3PXP',
			'\t\n\r ~!@#$%^&*()_+-=[]{}|;:\'",.<>?/\\'
		];

		for (const ecLevel of ['L', 'M', 'Q', 'H'] as const) {
			for (const text of payloads) {
				const qr = encodeQrCode(text, 4, ecLevel);
				assertCleanDecode(qr, text, ecLevel);
			}
		}
	});

	it('produces valid SVG paths for custom quiet zones (0, 2, 4, 8) and rejects invalid quiet zones', () => {
		for (const qz of [0, 2, 4, 8]) {
			const qr = encodeQrCode(sampleUri, qz, 'M');
			expect(qr.quietZone).toBe(qz);
			assertCleanDecode(qr, sampleUri, 'M');
		}
		expect(() => encodeQrCode('hi', -1)).toThrow(RangeError);
		expect(() => encodeQrCode('hi', 1.5)).toThrow(RangeError);
	});

	it('throws when payload exceeds Version 15 capacity for each EC level', () => {
		for (const ecLevel of ['L', 'M', 'Q', 'H'] as const) {
			const limit = isoByteCapacity(15, ecLevel);
			expect(() => encodeQrCode('a'.repeat(limit), 4, ecLevel)).not.toThrow();
			expect(() => encodeQrCode('a'.repeat(limit + 1), 4, ecLevel)).toThrow(
				/too long for QR code/i
			);
		}
	});

	it('recovers exact original payloads via Reed-Solomon decoding after matrix module corruption', () => {
		// Test single-block (v1), multi-block equal (v4/v6), and two-group unequal blocks (v8/v10/v15)
		// across all 4 EC levels by flipping modules directly inside the rendered QR matrices.
		const cases: ReadonlyArray<{ ecLevel: QrEcLevel; payload: string; expectedVersion: number }> = [
			{ ecLevel: 'L', payload: 'hello-v1-L', expectedVersion: 1 },
			{ ecLevel: 'M', payload: 'hello-v1-M', expectedVersion: 1 },
			{ ecLevel: 'Q', payload: 'hello-v1-Q', expectedVersion: 1 },
			{ ecLevel: 'H', payload: 'v1-H!', expectedVersion: 1 },
			{ ecLevel: 'M', payload: sampleUri, expectedVersion: 6 },
			{ ecLevel: 'Q', payload: sampleUri, expectedVersion: 8 },
			{ ecLevel: 'H', payload: sampleUri, expectedVersion: 9 },
			{ ecLevel: 'M', payload: '8'.repeat(150), expectedVersion: 8 },
			{ ecLevel: 'L', payload: 'X'.repeat(270), expectedVersion: 10 },
			{ ecLevel: 'H', payload: 'Z'.repeat(218), expectedVersion: 15 }
		];

		for (const { ecLevel, payload, expectedVersion } of cases) {
			const qr = encodeQrCode(payload, 4, ecLevel);
			expect(qr.version).toBe(expectedVersion);

			const [ecPerBlock, g1Blocks, g1Data, g2Blocks, g2Data] =
				ISO_TABLE_9[ecLevel][qr.version - 1]!;
			const totalBlocks = g1Blocks + g2Blocks;
			const maxErrorsPerBlock = Math.floor(ecPerBlock / 2);

			// Corrupt `maxErrorsPerBlock` distinct codewords in block 0 (spanning both data and EC bytes)
			// by flipping module pixels directly on a cloned matrix.
			const corrupted = qr.modules.map((row) => row.slice());
			const totalDataCodewords = g1Blocks * g1Data + g2Blocks * g2Data;
			for (let e = 0; e < maxErrorsPerBlock; e++) {
				// Pick interleaved codeword indices belonging to block 0:
				// first half in data region (row `e` of block 0), second half in EC region.
				const cwIdx =
					e < Math.floor(maxErrorsPerBlock / 2)
						? e * totalBlocks
						: totalDataCodewords + (e - Math.floor(maxErrorsPerBlock / 2)) * totalBlocks;
				const bitCoords = codewordBitCoords(qr.version, cwIdx);
				expect(bitCoords).toHaveLength(8);
				// Flip multiple bits inside this codeword so it's a non-trivial byte error
				for (const bitPos of [0, 3, 7]) {
					const [x, y] = bitCoords[bitPos]!;
					corrupted[y]![x] = !corrupted[y]![x];
				}
			}

			const decoded = decodeQrMatrix(corrupted);
			// Block 0 had non-zero syndromes and exact error count corrected
			expect(decoded.syndromesBeforeCorrection[0]!.some((s) => s !== 0)).toBe(true);
			expect(decoded.errorsCorrectedPerBlock[0]).toBe(maxErrorsPerBlock);
			// Other blocks remained clean
			for (let blk = 1; blk < totalBlocks; blk++) {
				expect(decoded.errorsCorrectedPerBlock[blk]).toBe(0);
			}
			// Full payload recovered bit-for-bit
			expect(decoded.text).toBe(payload);
		}
	});

	it('rejects matrices corrupted beyond Reed-Solomon or BCH format error bounds', () => {
		// Exceed v1-M RS capacity (ecPerBlock=10 -> max 5 codeword errors; corrupt 6)
		const qr = encodeQrCode('hello-v1-M', 4, 'M');
		const tooCorrupted = qr.modules.map((row) => row.slice());
		for (let cwIdx = 0; cwIdx < 6; cwIdx++) {
			const [x, y] = codewordBitCoords(qr.version, cwIdx)[0]!;
			tooCorrupted[y]![x] = !tooCorrupted[y]![x];
		}
		expect(() => decodeQrMatrix(tooCorrupted)).toThrow();

		// Flip a single format bit in copy 1 -> copy 1 vs copy 2 mismatch
		const badFormat = qr.modules.map((row) => row.slice());
		badFormat[0]![8] = !badFormat[0]![8];
		expect(() => decodeQrMatrix(badFormat)).toThrow(/Format info copies disagree/);
	});
});

describe('incremental pure-TS SHA-256', () => {
	it('matches NIST FIPS 180-4 test vectors', () => {
		const enc = new TextEncoder();
		expect(sha256Hex(new Uint8Array(0))).toBe(
			'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855'
		);
		expect(sha256Hex(enc.encode('abc'))).toBe(
			'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad'
		);
		expect(sha256Hex(enc.encode('abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq'))).toBe(
			'248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1'
		);
	});

	it('produces identical digests when streamed across arbitrary chunk boundaries', () => {
		const data = new Uint8Array(1000);
		for (let i = 0; i < data.length; i++) data[i] = (i * 31) & 0xff;
		const oneShot = sha256Hex(data);
		const streamed = new Sha256()
			.update(data.subarray(0, 17))
			.update(data.subarray(17, 193))
			.update(data.subarray(193, 700))
			.update(data.subarray(700))
			.digestHex();
		expect(streamed).toBe(oneShot);
	});
});
