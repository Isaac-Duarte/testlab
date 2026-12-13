import { describe, expect, it } from 'vitest';
import {
	formatCpuPct,
	formatDurationShort,
	formatLoadAvg,
	formatRamUsage,
	formatThroughput,
	retentionText,
	statsLine
} from './format.js';

describe('retentionText', () => {
	it('says years when it is whole years, days otherwise', () => {
		expect(retentionText(365)).toBe('1 year');
		expect(retentionText(730)).toBe('2 years');
		expect(retentionText(180)).toBe('180 days');
	});
});

describe('live machine stats formatting', () => {
	it('clamps and rounds CPU percentage', () => {
		expect(formatCpuPct(0)).toBe('0%');
		expect(formatCpuPct(14.4)).toBe('14%');
		expect(formatCpuPct(14.6)).toBe('15%');
		expect(formatCpuPct(-3)).toBe('0%');
		expect(formatCpuPct(130)).toBe('100%');
	});

	it('formats RAM used and total compactly', () => {
		expect(formatRamUsage(2150, 4096)).toBe('2.1 / 4 GB');
		expect(formatRamUsage(2048, 4096)).toBe('2 / 4 GB');
		expect(formatRamUsage(512, 4096)).toBe('512 MB / 4 GB');
		expect(formatRamUsage(256, 512)).toBe('256 / 512 MB');
	});

	it('renders CPU and RAM when balloon memory is available, and CPU-only otherwise', () => {
		expect(statsLine({ cpu_pct: 14.2, memory_used_mib: 2150, memory_total_mib: 4096 })).toBe(
			'CPU 14% · RAM 2.1 / 4 GB'
		);
		expect(statsLine({ cpu_pct: 50.0, memory_used_mib: null, memory_total_mib: 4096 })).toBe(
			'CPU 50%'
		);
	});

	it('formats throughput, durations, and load averages', () => {
		expect(formatThroughput(0)).toBe('0 B/s');
		expect(formatThroughput(420 * 1024)).toBe('420 KB/s');
		expect(formatThroughput(18.4 * 1024 * 1024)).toBe('18.4 MB/s');
		expect(formatThroughput(1.5 * 1024 ** 3)).toBe('1.5 GB/s');
		expect(formatDurationShort(42)).toBe('42s');
		expect(formatDurationShort(750)).toBe('12m');
		expect(formatDurationShort(3 * 3600 + 14 * 60)).toBe('3h 14m');
		expect(formatDurationShort(4 * 86400 + 6 * 3600)).toBe('4d 6h');
		expect(formatLoadAvg(1.24, 0.98, 0.85)).toBe('1.24 / 0.98 / 0.85');
	});
});
