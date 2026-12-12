import { createHash } from 'node:crypto';
import { describe, expect, it } from 'vitest';
import { Sha256, sha256Hex } from './sha256.js';

const enc = (s: string): Uint8Array => new TextEncoder().encode(s);

describe('Sha256 & sha256Hex (NIST FIPS 180-4)', () => {
	it('matches official NIST FIPS 180-4 SHA-256 test vectors', () => {
		// Empty message (0 bits)
		expect(sha256Hex(new Uint8Array(0))).toBe(
			'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855'
		);

		// Short 24-bit message: "abc"
		expect(sha256Hex(enc('abc'))).toBe(
			'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad'
		);

		// 448-bit (56-byte) message: forces a second padding block
		expect(sha256Hex(enc('abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq'))).toBe(
			'248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1'
		);

		// 896-bit (112-byte) multi-block message
		expect(
			sha256Hex(
				enc(
					'abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu'
				)
			)
		).toBe('cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1');
	});

	it('matches NIST 1,000,000-byte repetition vector when streamed incrementally', () => {
		const chunk = new Uint8Array(1000).fill(0x61); // 'a'
		const hasher = new Sha256();
		for (let i = 0; i < 1000; i++) {
			hasher.update(chunk);
		}
		expect(hasher.digestHex()).toBe(
			'cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0'
		);
	});

	it('matches node:crypto across block padding boundaries and arbitrary binary bytes', () => {
		const lengths = [0, 1, 55, 56, 57, 63, 64, 65, 119, 120, 127, 128, 129, 256, 513];
		for (const len of lengths) {
			const bytes = new Uint8Array(len);
			for (let i = 0; i < len; i++) {
				bytes[i] = (i * 131 + 17) & 0xff;
			}
			const expected = createHash('sha256').update(bytes).digest('hex');
			expect(sha256Hex(bytes)).toBe(expected);
		}

		// All 256 byte values 0x00..0xff
		const allBytes = Uint8Array.from({ length: 256 }, (_, i) => i);
		expect(sha256Hex(allBytes)).toBe(createHash('sha256').update(allBytes).digest('hex'));
	});

	it('produces identical digests for arbitrary chunk boundaries and non-zero subarray offsets', () => {
		const payload = Uint8Array.from({ length: 300 }, (_, i) => (i * 37 + 9) & 0xff);
		const expected = createHash('sha256').update(payload).digest('hex');

		const chunkSizes = [1, 3, 7, 16, 31, 63, 64, 65, 128];
		for (const step of chunkSizes) {
			const hasher = new Sha256();
			for (let off = 0; off < payload.length; off += step) {
				hasher.update(payload.subarray(off, Math.min(off + step, payload.length)));
			}
			expect(hasher.digestHex()).toBe(expected);
		}

		// Explicit uneven chunks + empty updates + subarray with non-zero byteOffset
		const padded = new Uint8Array(payload.length + 19);
		padded.fill(0xee);
		padded.set(payload, 11);
		const slice = padded.subarray(11, 11 + payload.length);
		const hasher = new Sha256();
		hasher.update(new Uint8Array(0));
		hasher.update(slice.subarray(0, 5));
		hasher.update(slice.subarray(5, 70));
		hasher.update(new Uint8Array(0));
		hasher.update(slice.subarray(70, 199));
		hasher.update(slice.subarray(199));
		expect(hasher.digestHex()).toBe(expected);
	});

	it('is idempotent on repeated digestHex() calls and rejects update() after finalization', () => {
		const hasher = new Sha256().update(enc('abc'));
		const first = hasher.digestHex();
		const second = hasher.digestHex();
		expect(first).toBe('ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad');
		expect(second).toBe(first);
		expect(() => hasher.update(enc('more'))).toThrow('Sha256 already finalized');
	});
});
