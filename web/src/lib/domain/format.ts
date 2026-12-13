// Numbers with units, dates people read, and times left (Voice page: house rules).
import type { MachineStats } from '#lib/api/types/MachineStats.js';
import type { Resources } from '#lib/api/types/Resources.js';

/** MiB → "8 GB" / "3.5 GB" / "512 MB". The UI says GB (binary under the hood, like labd). */
export function gb(mib: number): string {
	if (mib < 1024) return `${Math.round(mib)} MB`;
	const g = mib / 1024;
	return `${Number.isInteger(g) || g >= 10 ? Math.round(g) : g.toFixed(1)} GB`;
}

/** MiB → number of GB for meters and inputs (1 decimal). */
export function gbNum(mib: number): number {
	return Math.round((mib / 1024) * 10) / 10;
}

/** "8 GB, 4 vCPU" (the card line). */
export function sizeLine(r: Resources): string {
	return `${gb(r.memory_mib)}, ${r.vcpus} vCPU`;
}

/** "8 GB RAM, 4 vCPU, 80 GB disk" (detail and review). */
export function sizeFull(r: Resources): string {
	return `${gb(r.memory_mib)} RAM, ${r.vcpus} vCPU, ${r.disk_gib} GB disk`;
}

export function plural(n: number, one: string, many = `${one}s`): string {
	return `${n} ${n === 1 ? one : many}`;
}

const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const pad = (n: number) => String(n).padStart(2, '0');

function sameDay(a: Date, b: Date) {
	return (
		a.getFullYear() === b.getFullYear() &&
		a.getMonth() === b.getMonth() &&
		a.getDate() === b.getDate()
	);
}

/** "Today 09:42", "Yesterday 17:40", "12 Nov 2026, 14:05" (local time). */
export function dateTime(iso: string, now = new Date()): string {
	const d = new Date(iso);
	if (Number.isNaN(d.getTime())) return iso;
	const hm = `${pad(d.getHours())}:${pad(d.getMinutes())}`;
	if (sameDay(d, now)) return `Today ${hm}`;
	const y = new Date(now);
	y.setDate(now.getDate() - 1);
	if (sameDay(d, y)) return `Yesterday ${hm}`;
	return `${d.getDate()} ${MONTHS[d.getMonth()]} ${d.getFullYear()}, ${hm}`;
}

/** "12 Nov 2026" (local). */
export function dateOnly(iso: string): string {
	const d = new Date(iso);
	if (Number.isNaN(d.getTime())) return iso;
	return `${d.getDate()} ${MONTHS[d.getMonth()]} ${d.getFullYear()}`;
}

/** Audit log: local time with seconds ("Today 10:44:02", "7 Dec 17:40:22"). */
export function auditTime(iso: string, now = new Date()): string {
	const d = new Date(iso);
	if (Number.isNaN(d.getTime())) return iso;
	const t = `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
	if (sameDay(d, now)) return `Today ${t}`;
	const yr = d.getFullYear() === now.getFullYear() ? '' : ` ${d.getFullYear()}`;
	return `${d.getDate()} ${MONTHS[d.getMonth()]}${yr} ${t}`;
}

/** The exact UTC time for hover titles: "2026-12-08 10:44:02 UTC". */
export function utcTitle(iso: string): string {
	const d = new Date(iso);
	if (Number.isNaN(d.getTime())) return iso;
	return `${d.toISOString().slice(0, 19).replace('T', ' ')} UTC`;
}

/** "just now", "5 min ago", "3 hours ago", "2 days ago". */
export function ago(iso: string, now = Date.now()): string {
	const s = Math.max(0, (now - new Date(iso).getTime()) / 1000);
	if (s < 45) return 'just now';
	const m = Math.round(s / 60);
	if (m < 60) return `${m} min ago`;
	const h = Math.round(m / 60);
	if (h < 24) return plural(h, 'hour') + ' ago';
	return plural(Math.round(h / 24), 'day') + ' ago';
}

/** Rounded time left: "less than a minute left", "about 4 min left", "about 1 h 20 min left". */
export function timeLeft(seconds: number | null | undefined): string {
	if (seconds === null || seconds === undefined) return '';
	if (seconds < 60) return 'less than a minute left';
	const m = Math.round(seconds / 60);
	if (m < 60) return `about ${m} min left`;
	const h = Math.floor(m / 60);
	const rest = m % 60;
	return `about ${h} h${rest ? ` ${rest} min` : ''} left`;
}

/** "Dana Kim" → "DK", "dana@example.com" → "DA". */
export function initials(name: string): string {
	const base = name.split('@')[0] ?? '';
	const parts = base.split(/[\s._-]+/).filter(Boolean);
	const [p0, p1] = parts;
	if (p0 && p1) return (p0.charAt(0) + p1.charAt(0)).toUpperCase();
	return base.slice(0, 2).toUpperCase();
}

export function firstName(name: string): string {
	return (name.split('@')[0] ?? '').split(/\s+/)[0] ?? '';
}

/** Bytes → "12 GB" / "1.8 TB" / "640 MB" (binary, like `gb`), for disks and archives. */
export function diskSize(bytes: number): string {
	if (bytes > 0 && bytes < 1024 ** 2) return 'under 1 MB';
	const tib = bytes / 1024 ** 4;
	if (tib >= 1) return `${tib >= 10 ? Math.round(tib) : tib.toFixed(1)} TB`;
	return gb(bytes / 1024 ** 2);
}

/** "1 year", "2 years", "180 days": how long the audit log is kept. */
export function retentionText(days: number): string {
	if (days % 365 === 0) return days === 365 ? '1 year' : `${days / 365} years`;
	return days === 1 ? '1 day' : `${days} days`;
}

/** Guest CPU utilization (0..100) → "14%". */
export function formatCpuPct(cpuPct: number): string {
	const clamped = Math.min(100, Math.max(0, Number.isFinite(cpuPct) ? cpuPct : 0));
	return `${Math.round(clamped)}%`;
}

/** Live guest RAM used/total → "2.1 / 4 GB", "512 MB / 4 GB", or "256 / 512 MB". */
export function formatRamUsage(usedMib: number, totalMib: number): string {
	const used = gb(usedMib);
	const total = gb(totalMib);
	if (used.endsWith(' GB') && total.endsWith(' GB')) {
		return `${used.slice(0, -3)} / ${total}`;
	}
	if (used.endsWith(' MB') && total.endsWith(' MB')) {
		return `${used.slice(0, -3)} / ${total}`;
	}
	return `${used} / ${total}`;
}

/** Compact live usage line for a running machine: "CPU 14% · RAM 2.1 / 4 GB" or "CPU 14%". */
export function statsLine(stats: MachineStats): string {
	const cpu = `CPU ${formatCpuPct(stats.cpu_pct)}`;
	if (stats.memory_used_mib === null || stats.memory_used_mib === undefined) {
		return cpu;
	}
	return `${cpu} · RAM ${formatRamUsage(stats.memory_used_mib, stats.memory_total_mib)}`;
}

/** Bytes/sec → "0 B/s", "420 KB/s", "18.4 MB/s", "1.2 GB/s". */
export function formatThroughput(bytesPerSec: number): string {
	const v = Math.max(0, Number.isFinite(bytesPerSec) ? bytesPerSec : 0);
	if (v < 1024) return `${Math.round(v)} B/s`;
	const kb = v / 1024;
	if (kb < 1024) return `${kb >= 100 ? Math.round(kb) : kb.toFixed(1)} KB/s`;
	const mb = kb / 1024;
	if (mb < 1024) return `${mb >= 100 ? Math.round(mb) : mb.toFixed(1)} MB/s`;
	const gbRate = mb / 1024;
	return `${gbRate >= 10 ? Math.round(gbRate) : gbRate.toFixed(1)} GB/s`;
}

/** Compact uptime/duration in seconds → "45s", "12m", "3h 14m", "4d 6h". */
export function formatDurationShort(seconds: number): string {
	const s = Math.max(0, Math.floor(Number.isFinite(seconds) ? seconds : 0));
	if (s < 60) return `${s}s`;
	const m = Math.floor(s / 60);
	if (m < 60) return `${m}m`;
	const h = Math.floor(m / 60);
	const remM = m % 60;
	if (h < 24) return remM > 0 ? `${h}h ${remM}m` : `${h}h`;
	const d = Math.floor(h / 24);
	const remH = h % 24;
	return remH > 0 ? `${d}d ${remH}h` : `${d}d`;
}

/** Format 1m / 5m / 15m load averages concisely: "1.24 / 0.98 / 0.85". */
export function formatLoadAvg(m1?: number, m5?: number, m15?: number): string {
	const parts = [m1, m5, m15]
		.filter((v): v is number => v !== undefined && Number.isFinite(v))
		.map((v) => v.toFixed(2));
	return parts.join(' / ');
}
