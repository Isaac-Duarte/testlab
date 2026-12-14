// Client-side ISO/IEC 18004 QR Code wrapper backed by `uqr` (pure TypeScript, zero deps).
// Renders `otpauth://` URIs as compact SVG path geometry for TOTP 2FA enrollment.
import { encode } from 'uqr';

export type QrEcLevel = 'L' | 'M' | 'Q' | 'H';

export interface QrMatrix {
	version: number;
	ecLevel: QrEcLevel;
	size: number;
	quietZone: number;
	modules: boolean[][];
	viewBox: string;
	path: string;
}

/** Encode a UTF-8 string (e.g. an `otpauth://totp/...` URI) as a QR code matrix + SVG path. */
export function encodeQrCode(text: string, quietZone = 4, ecLevel: QrEcLevel = 'M'): QrMatrix {
	if (!Number.isInteger(quietZone) || quietZone < 0) {
		throw new RangeError('quietZone must be a non-negative integer');
	}
	const { version, size, data } = encode(text, { ecc: ecLevel, border: 0 });
	const cmds: string[] = [];
	for (let y = 0; y < size; y++) {
		const row = data[y]!;
		let x = 0;
		while (x < size) {
			if (!row[x]) {
				x++;
				continue;
			}
			const start = x;
			while (x < size && row[x]) x++;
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
		modules: data,
		viewBox: `0 0 ${total} ${total}`,
		path: cmds.join('')
	};
}
