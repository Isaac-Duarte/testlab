import { describe, expect, it } from 'vitest';
import { encodeQrCode } from './qr.js';
import { Sha256, sha256Hex } from './sha256.js';

describe('pure client-side QR SVG encoder', () => {
	const sampleUri =
		'otpauth://totp/Testlab:alice@example.com?secret=JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP&issuer=Testlab';

	it('encodes an otpauth:// URI into a valid ISO QR matrix and SVG path', () => {
		const qr = encodeQrCode(sampleUri);
		expect(qr.version).toBeGreaterThanOrEqual(5);
		expect(qr.size).toBe(qr.version * 4 + 17);
		expect(qr.modules).toHaveLength(qr.size);
		expect(qr.modules[0]).toHaveLength(qr.size);
		expect(qr.viewBox).toBe(`0 0 ${qr.size + 8} ${qr.size + 8}`);
		expect(qr.path.startsWith('M')).toBe(true);
		expect(qr.path).toContain('v1h-');

		// Verify top-left 7x7 finder pattern (dark outer ring, light ring, 3x3 dark center)
		for (let i = 0; i < 7; i++) {
			expect(qr.modules[0]![i]).toBe(true);
			expect(qr.modules[6]![i]).toBe(true);
			expect(qr.modules[i]![0]).toBe(true);
			expect(qr.modules[i]![6]).toBe(true);
		}
		expect(qr.modules[1]![1]).toBe(false);
		expect(qr.modules[3]![3]).toBe(true);

		// Verify top-right and bottom-left finder centers
		expect(qr.modules[3]![qr.size - 4]).toBe(true);
		expect(qr.modules[qr.size - 4]![3]).toBe(true);

		// Verify fixed dark module at (8, size - 8)
		expect(qr.modules[qr.size - 8]![8]).toBe(true);

		// Verify timing pattern alternation between finders
		for (let i = 8; i < qr.size - 8; i++) {
			expect(qr.modules[6]![i]).toBe(i % 2 === 0);
			expect(qr.modules[i]![6]).toBe(i % 2 === 0);
		}
	});

	it('is deterministic and supports short payloads (Version 1)', () => {
		const a = encodeQrCode('hello');
		const b = encodeQrCode('hello');
		expect(a.version).toBe(1);
		expect(a.size).toBe(21);
		expect(a.path).toBe(b.path);
	});

	it('writes identical ISO/IEC 18004 format info bit-for-bit in both copies', () => {
		for (const payload of ['hello', sampleUri]) {
			const { modules, size } = encodeQrCode(payload);
			// Read Copy 1 (bits 0..14) around top-left finder:
			const copy1: boolean[] = [
				modules[0]![8]!,
				modules[1]![8]!,
				modules[2]![8]!,
				modules[3]![8]!,
				modules[4]![8]!,
				modules[5]![8]!,
				modules[7]![8]!,
				modules[8]![8]!,
				modules[8]![7]!,
				modules[8]![5]!,
				modules[8]![4]!,
				modules[8]![3]!,
				modules[8]![2]!,
				modules[8]![1]!,
				modules[8]![0]!
			];
			// Read Copy 2 (bits 0..14) around top-right and bottom-left finders:
			const copy2: boolean[] = [
				modules[8]![size - 1]!,
				modules[8]![size - 2]!,
				modules[8]![size - 3]!,
				modules[8]![size - 4]!,
				modules[8]![size - 5]!,
				modules[8]![size - 6]!,
				modules[8]![size - 7]!,
				modules[8]![size - 8]!,
				modules[size - 7]![8]!,
				modules[size - 6]![8]!,
				modules[size - 5]![8]!,
				modules[size - 4]![8]!,
				modules[size - 3]![8]!,
				modules[size - 2]![8]!,
				modules[size - 1]![8]!
			];
			expect(copy1).toEqual(copy2);

			// Unmask format bits (^ 0x5412) and verify EC Level M (top 2 bits === 00).
			let raw = 0;
			for (let i = 0; i < 15; i++) {
				if (copy1[i]) raw |= 1 << i;
			}
			const unmasked = raw ^ 0x5412;
			const ecLevel = (unmasked >>> 13) & 0b11;
			expect(ecLevel).toBe(0b00);
		}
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
