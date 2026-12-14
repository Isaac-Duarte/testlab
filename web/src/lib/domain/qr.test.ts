import { describe, expect, it } from 'vitest';
import { encodeQrCode, type QrEcLevel } from './qr.js';

describe('encodeQrCode', () => {
	it('encodes an otpauth:// TOTP URI with standard finder patterns and quiet zone', () => {
		const uri =
			'otpauth://totp/Testlab:alice@example.com?secret=JBSWY3DPEHPK3PXP&issuer=Testlab&digits=6&period=30';
		const qr = encodeQrCode(uri);

		expect(qr.ecLevel).toBe('M');
		expect(qr.quietZone).toBe(4);
		expect(qr.size).toBe(qr.version * 4 + 17);
		expect(qr.modules).toHaveLength(qr.size);
		expect(qr.viewBox).toBe(`0 0 ${qr.size + 8} ${qr.size + 8}`);
		expect(qr.path).toMatch(/^M\d+ \d+h\d+v1h-\d+z/);

		// Top-left 7x7 finder outer border is dark.
		for (let i = 0; i < 7; i++) {
			expect(qr.modules[0]![i]).toBe(true);
			expect(qr.modules[6]![i]).toBe(true);
			expect(qr.modules[i]![0]).toBe(true);
			expect(qr.modules[i]![6]).toBe(true);
		}
	});

	it('respects custom quietZone and error-correction levels', () => {
		for (const ec of ['L', 'M', 'Q', 'H'] as QrEcLevel[]) {
			const qr = encodeQrCode('https://testlab.example/2fa', 2, ec);
			expect(qr.ecLevel).toBe(ec);
			expect(qr.viewBox).toBe(`0 0 ${qr.size + 4} ${qr.size + 4}`);
		}
	});

	it('handles empty and multi-byte UTF-8 inputs deterministically', () => {
		const a = encodeQrCode('héllo 世界');
		const b = encodeQrCode('héllo 世界');
		expect(a.path).toBe(b.path);
		expect(encodeQrCode('').size).toBe(21);
	});

	it('rejects invalid quietZone values', () => {
		expect(() => encodeQrCode('abc', -1)).toThrow(RangeError);
		expect(() => encodeQrCode('abc', 1.5)).toThrow(RangeError);
	});
});
